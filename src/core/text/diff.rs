//! diff.rs
//! core::text::diff
//!
//! Shared unified-diff engine (similar) behind file-diff, dryRun previews, and file-replace.
//! CRLF is folded to LF before diffing so an EOL-only difference never floods every hunk; eolChanged reports it instead.
//! The context radius is clamped to MAX_DIFF_CONTEXT so similar's hunk grouping cannot overflow.
//!

use similar::{Algorithm, DiffTag, TextDiff, WhitespaceMode};
use std::borrow::Cow;
use std::time::Duration;

// 문맥 줄 상한 (similar n*2 overflow 방지)
pub const MAX_DIFF_CONTEXT: usize = 10_000;

// 1. Diff spec ----------------------------------------------------------------
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DiffAlgorithm {
    #[default]
    Myers,
    Patience,
    Histogram,
}
impl DiffAlgorithm {
    pub fn parse_name(name: &str) -> Result<Self, String> {
        match name.to_ascii_lowercase().as_str() {
            "myers" => Ok(Self::Myers),
            "patience" => Ok(Self::Patience),
            "histogram" => Ok(Self::Histogram),
            other => Err(format!(
                "Unknown diff algorithm '{other}'; use myers, patience, or histogram"
            )),
        }
    }
    fn engine(self) -> Algorithm {
        match self {
            Self::Myers => Algorithm::Myers,
            Self::Patience => Algorithm::Patience,
            Self::Histogram => Algorithm::Histogram,
        }
    }
}
#[derive(Clone, Copy, Debug)]
pub struct DiffSpec {
    pub context: usize,
    pub algorithm: DiffAlgorithm,
    pub ignore_whitespace: bool,
    pub timeout: Duration,
}
impl Default for DiffSpec {
    fn default() -> Self {
        Self {
            context: 3,
            algorithm: DiffAlgorithm::Myers,
            ignore_whitespace: false,
            // 대형 입력 상한 (초과 시 근사 diff)
            timeout: Duration::from_millis(500),
        }
    }
}
#[derive(Debug, Default)]
pub struct DiffSummary {
    pub unified: String,
    pub insertions: usize,
    pub deletions: usize,
    pub hunks: usize,
    pub identical: bool,
    pub eol_changed: bool,
}

// 2. Unified diff -------------------------------------------------------------
pub fn render_unified_diff(
    old: &str,
    new: &str,
    old_label: &str,
    new_label: &str,
    spec: &DiffSpec,
) -> DiffSummary {
    let old_text = fold_crlf(old);
    let new_text = fold_crlf(new);
    // 종결자 양식 차이, 또는 접기 후 동일한 원본 차이
    let eol_changed = match (line_ending_style(old), line_ending_style(new)) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    } || (old != new && old_text == new_text);
    let context = spec.context.min(MAX_DIFF_CONTEXT);
    let mode = if spec.ignore_whitespace {
        WhitespaceMode::IgnoreChanges
    } else {
        WhitespaceMode::Exact
    };
    let diff = TextDiff::configure()
        .algorithm(spec.algorithm.engine())
        .timeout(spec.timeout)
        .whitespace_mode(mode)
        .diff_lines(old_text.as_ref(), new_text.as_ref());

    // 줄 단위 증감 집계
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for op in diff.ops() {
        match op.tag() {
            DiffTag::Equal => {}
            DiffTag::Delete => deletions += op.old_range().len(),
            DiffTag::Insert => insertions += op.new_range().len(),
            DiffTag::Replace => {
                deletions += op.old_range().len();
                insertions += op.new_range().len();
            }
        }
    }
    let identical = insertions == 0 && deletions == 0;
    if identical {
        return DiffSummary {
            identical,
            eol_changed,
            ..DiffSummary::default()
        };
    }
    let hunks = diff
        .grouped_ops(context)
        .iter()
        .filter(|group| !group.is_empty())
        .count();
    let unified = diff
        .unified_diff()
        .context_radius(context)
        .header(old_label, new_label)
        .missing_newline_hint(true)
        .to_string();
    DiffSummary {
        unified,
        insertions,
        deletions,
        hunks,
        identical,
        eol_changed,
    }
}
// 2b. Span-driven diff (file-replace large files) -----------------------------
// Edits are sorted non-overlapping spans mapping old bytes to replacement bytes in new.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiffEditSpan {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
}
#[derive(Clone, Debug)]
struct SpanBlock {
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
}
// Split one split_inclusive('\n') line into its CRLF-folded content and termination flag.
fn split_line_ending(line: &str) -> (&str, bool) {
    if let Some(content) = line.strip_suffix("\r\n") {
        (content, true)
    } else if let Some(content) = line.strip_suffix('\n') {
        (content, true)
    } else {
        (line, false)
    }
}
fn folded_line_eq(left: &str, right: &str) -> bool {
    split_line_ending(left) == split_line_ending(right)
}
fn split_diff_lines(text: &str) -> (Vec<&str>, Vec<usize>) {
    let mut lines = Vec::new();
    let mut starts = Vec::new();
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        starts.push(offset);
        lines.push(line);
        offset += line.len();
    }
    (lines, starts)
}
fn folded_slices_eq(old: &[&str], new: &[&str]) -> bool {
    old.len() == new.len()
        && old
            .iter()
            .zip(new)
            .all(|(left, right)| folded_line_eq(left, right))
}
fn line_containing(starts: &[usize], offset: usize) -> usize {
    starts
        .partition_point(|&start| start <= offset)
        .saturating_sub(1)
}
fn boundary_index(
    starts: &[usize],
    line_count: usize,
    text_len: usize,
    offset: usize,
) -> Option<usize> {
    if offset == text_len {
        return Some(line_count);
    }
    starts.binary_search(&offset).ok()
}
fn is_new_line_boundary(bytes: &[u8], offset: usize) -> bool {
    offset == 0 || bytes.get(offset - 1) == Some(&b'\n')
}
// Map an old byte boundary to its new position: prefer_after selects the end of a zero-length insertion.
fn map_offset(edits: &[DiffEditSpan], offset: usize, prefer_after: bool) -> Option<usize> {
    // Edits ending before offset only shift it; old_end is non-decreasing, so skip them by binary search.
    let mut index = edits.partition_point(|edit| edit.old_end < offset);
    let (mut prev_old, mut prev_new) = match index.checked_sub(1) {
        Some(before) => (edits[before].old_end, edits[before].new_end),
        None => (0, 0),
    };
    while index < edits.len() {
        let edit = edits[index];
        if offset < edit.old_start {
            if offset < prev_old {
                return None;
            }
            return Some(prev_new + (offset - prev_old));
        }
        if offset < edit.old_end {
            if offset == edit.old_start {
                return Some(edit.new_start);
            }
            return None;
        }
        if edit.old_start == edit.old_end && offset == edit.old_start {
            return Some(if prefer_after {
                edit.new_end
            } else {
                edit.new_start
            });
        }
        if offset == edit.old_end {
            let next_same = edits
                .get(index + 1)
                .is_some_and(|next| next.old_start == offset);
            if !next_same {
                return Some(edit.new_end);
            }
        }
        prev_old = edit.old_end;
        prev_new = edit.new_end;
        index += 1;
    }
    if offset < prev_old {
        return None;
    }
    Some(prev_new + (offset - prev_old))
}
fn push_hunk_range(out: &mut String, start: usize, end: usize) {
    let len = end.saturating_sub(start);
    if len == 1 {
        out.push_str(&(start + 1).to_string());
    } else if len == 0 {
        out.push_str(&format!("{start},0"));
    } else {
        out.push_str(&format!("{},{}", start + 1, len));
    }
}
fn push_diff_line(out: &mut String, tag: char, line: &str) {
    let (content, terminated) = split_line_ending(line);
    out.push(tag);
    out.push_str(content);
    if terminated {
        out.push('\n');
    } else {
        out.push_str("\n\\ No newline at end of file\n");
    }
}
// Exact line diff for edit spans; None falls back to render_unified_diff when a shape is unsupported.
pub fn render_unified_diff_with_edits(
    old: &str,
    new: &str,
    edits: &[DiffEditSpan],
    old_label: &str,
    new_label: &str,
    spec: &DiffSpec,
) -> Option<DiffSummary> {
    if spec.ignore_whitespace || (edits.is_empty() && old != new) {
        return None;
    }
    let mut prev_old = 0usize;
    let mut prev_new = 0usize;
    for edit in edits {
        if edit.old_start < prev_old
            || edit.old_end < edit.old_start
            || edit.new_start < prev_new
            || edit.new_end < edit.new_start
        {
            return None;
        }
        old.get(edit.old_start..edit.old_end)?;
        new.get(edit.new_start..edit.new_end)?;
        if edit.old_start - prev_old != edit.new_start - prev_new {
            return None;
        }
        prev_old = edit.old_end;
        prev_new = edit.new_end;
    }
    if old.len() - prev_old != new.len() - prev_new {
        return None;
    }
    let old_style = line_ending_style(old);
    let new_style = line_ending_style(new);
    let style_changed = match (old_style, new_style) {
        (Some(left), Some(right)) => left != right,
        _ => false,
    };
    if old == new {
        return Some(DiffSummary {
            identical: true,
            eol_changed: style_changed,
            ..DiffSummary::default()
        });
    }
    let (old_lines, old_starts) = split_diff_lines(old);
    let (new_lines, new_starts) = split_diff_lines(new);
    // Initial per-edit affected line ranges, merged when touching.
    let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
    for edit in edits {
        let old_slice = old.get(edit.old_start..edit.old_end)?;
        let new_slice = new.get(edit.new_start..edit.new_end)?;
        if old_slice == new_slice {
            continue;
        }
        let range = if edit.old_start == edit.old_end {
            let offset = edit.old_start;
            if is_new_line_boundary(old.as_bytes(), offset) {
                let idx = if offset == old.len() {
                    old_lines.len()
                } else {
                    old_starts.binary_search(&offset).ok()?
                };
                if new_slice.ends_with('\n') || idx == old_lines.len() {
                    idx..idx
                } else {
                    idx..(idx + 1).min(old_lines.len())
                }
            } else {
                let idx = line_containing(&old_starts, offset);
                idx..idx + 1
            }
        } else {
            let first = line_containing(&old_starts, edit.old_start);
            let last = line_containing(&old_starts, edit.old_end - 1);
            first..last + 1
        };
        if let Some(last) = ranges.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            continue;
        }
        ranges.push(range);
    }
    // Map merged old ranges to new line ranges, expanding the end when a consumed newline merges the next line.
    let mut blocks: Vec<SpanBlock> = Vec::with_capacity(ranges.len());
    for range in ranges {
        let start_offset = if range.start == old_lines.len() {
            old.len()
        } else {
            *old_starts.get(range.start)?
        };
        let new_start_offset = map_offset(edits, start_offset, false)?;
        if !is_new_line_boundary(new.as_bytes(), new_start_offset) {
            return None;
        }
        let mut end_line = range.end;
        let new_end_offset = loop {
            let end_offset = if end_line == old_lines.len() {
                old.len()
            } else {
                *old_starts.get(end_line)?
            };
            let mapped = map_offset(edits, end_offset, true)?;
            if mapped == new.len() || is_new_line_boundary(new.as_bytes(), mapped) {
                break mapped;
            }
            if end_line == old_lines.len() {
                return None;
            }
            end_line += 1;
        };
        let new_start = boundary_index(&new_starts, new_lines.len(), new.len(), new_start_offset)?;
        let new_end = boundary_index(&new_starts, new_lines.len(), new.len(), new_end_offset)?;
        blocks.push(SpanBlock {
            old: range.start..end_line,
            new: new_start..new_end,
        });
    }
    // Drop folded-equal blocks (EOL-only edits).
    let mut changed: Vec<SpanBlock> = Vec::with_capacity(blocks.len());
    for block in blocks {
        if folded_slices_eq(&old_lines[block.old.clone()], &new_lines[block.new.clone()]) {
            continue;
        }
        changed.push(block);
    }
    if changed.is_empty() {
        if !folded_slices_eq(&old_lines, &new_lines) {
            return None;
        }
        return Some(DiffSummary {
            identical: true,
            eol_changed: style_changed || old != new,
            ..DiffSummary::default()
        });
    }
    // Verify unchanged gaps align line for line and fold-equal.
    let mut prev_old_end = 0usize;
    let mut prev_new_end = 0usize;
    for block in &changed {
        if block.old.start < prev_old_end || block.new.start < prev_new_end {
            return None;
        }
        if block.old.start - prev_old_end != block.new.start - prev_new_end {
            return None;
        }
        if !folded_slices_eq(
            &old_lines[prev_old_end..block.old.start],
            &new_lines[prev_new_end..block.new.start],
        ) {
            return None;
        }
        prev_old_end = block.old.end;
        prev_new_end = block.new.end;
    }
    if old_lines.len() - prev_old_end != new_lines.len() - prev_new_end
        || !folded_slices_eq(&old_lines[prev_old_end..], &new_lines[prev_new_end..])
    {
        return None;
    }
    let context = spec.context.min(MAX_DIFF_CONTEXT);
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for block in &changed {
        deletions += block.old.len();
        insertions += block.new.len();
    }
    // Group changed blocks whose surrounding context overlaps.
    let mut groups: Vec<std::ops::Range<usize>> = Vec::new();
    let mut group_start = 0usize;
    for index in 1..changed.len() {
        let gap = changed[index].old.start - changed[index - 1].old.end;
        if gap > context * 2 {
            groups.push(group_start..index);
            group_start = index;
        }
    }
    groups.push(group_start..changed.len());
    let mut unified = String::new();
    unified.push_str("--- ");
    unified.push_str(old_label);
    unified.push_str("\n+++ ");
    unified.push_str(new_label);
    unified.push('\n');
    for group in &groups {
        let first = &changed[group.start];
        let last = &changed[group.end - 1];
        let lead_limit = if group.start == 0 {
            first.old.start
        } else {
            first.old.start - changed[group.start - 1].old.end
        };
        let lead = context.min(lead_limit);
        let tail = context.min(old_lines.len() - last.old.end);
        let old_hunk_start = first.old.start - lead;
        let new_hunk_start = first.new.start - lead;
        let old_hunk_end = last.old.end + tail;
        let new_hunk_end = last.new.end + tail;
        unified.push_str("@@ -");
        push_hunk_range(&mut unified, old_hunk_start, old_hunk_end);
        unified.push_str(" +");
        push_hunk_range(&mut unified, new_hunk_start, new_hunk_end);
        unified.push_str(" @@\n");
        for line in &old_lines[old_hunk_start..first.old.start] {
            push_diff_line(&mut unified, ' ', line);
        }
        for (offset, block) in changed[group.start..group.end].iter().enumerate() {
            if offset > 0 {
                let previous = &changed[group.start + offset - 1];
                for line in &old_lines[previous.old.end..block.old.start] {
                    push_diff_line(&mut unified, ' ', line);
                }
            }
            for line in &old_lines[block.old.clone()] {
                push_diff_line(&mut unified, '-', line);
            }
            for line in &new_lines[block.new.clone()] {
                push_diff_line(&mut unified, '+', line);
            }
        }
        for line in &old_lines[last.old.end..old_hunk_end] {
            push_diff_line(&mut unified, ' ', line);
        }
    }
    Some(DiffSummary {
        unified,
        insertions,
        deletions,
        hunks: groups.len(),
        identical: false,
        eol_changed: style_changed,
    })
}
// 줄 종결자 양식 (종결자 없으면 None)
pub fn line_ending_style(text: &str) -> Option<&'static str> {
    let bytes = text.as_bytes();
    let has_crlf = text.contains("\r\n");
    let has_bare_lf = memchr::memchr_iter(b'\n', bytes)
        .any(|at| at.checked_sub(1).and_then(|before| bytes.get(before)) != Some(&b'\r'));
    match (has_crlf, has_bare_lf) {
        (true, true) => Some("mixed"),
        (true, false) => Some("CRLF"),
        (false, true) => Some("LF"),
        (false, false) => None,
    }
}
fn fold_crlf(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_git_style_hunks_with_counts() {
        let summary = render_unified_diff(
            "a\nb\nc\n",
            "a\nB\nc\nd\n",
            "a/x.txt",
            "b/x.txt",
            &DiffSpec::default(),
        );
        assert!(!summary.identical);
        assert_eq!((summary.insertions, summary.deletions), (2, 1));
        assert_eq!(summary.hunks, 1);
        assert!(summary.unified.starts_with("--- a/x.txt\n+++ b/x.txt\n@@ "));
        assert!(summary.unified.contains("-b\n+B\n"), "{}", summary.unified);
    }
    #[test]
    fn eol_only_change_is_identical_but_flagged() {
        let summary = render_unified_diff("a\r\nb\r\n", "a\nb\n", "a", "b", &DiffSpec::default());
        assert!(summary.identical);
        assert!(summary.eol_changed);
        assert!(summary.unified.is_empty());
    }
    #[test]
    fn crlf_edit_shows_only_the_changed_line() {
        let summary = render_unified_diff(
            "one\r\ntwo\r\nthree\r\n",
            "one\r\nTWO\r\nthree\r\n",
            "a",
            "b",
            &DiffSpec::default(),
        );
        assert_eq!((summary.insertions, summary.deletions), (1, 1));
        assert!(!summary.unified.contains('\r'));
        assert!(!summary.eol_changed);
    }
    #[test]
    fn missing_trailing_newline_is_hinted() {
        let summary = render_unified_diff("a\n", "a\nb", "a", "b", &DiffSpec::default());
        assert!(summary.unified.contains("\\ No newline at end of file"));
    }
    #[test]
    fn whitespace_mode_ignores_indent_changes() {
        let spec = DiffSpec {
            ignore_whitespace: true,
            ..DiffSpec::default()
        };
        let summary = render_unified_diff("  x\n", "    x\n", "a", "b", &spec);
        assert!(summary.identical);
    }
    #[test]
    fn huge_context_is_clamped_instead_of_overflowing() {
        let expected =
            render_unified_diff("a\nb\nc\n", "a\nB\nc\n", "a", "b", &DiffSpec::default());
        for context in [usize::MAX, 1usize << 63] {
            let spec = DiffSpec {
                context,
                ..DiffSpec::default()
            };
            let summary = render_unified_diff("a\nb\nc\n", "a\nB\nc\n", "a", "b", &spec);
            assert_eq!(summary.unified, expected.unified, "context {context}");
            assert_eq!(summary.hunks, 1);
        }
    }
    #[test]
    fn mixed_line_endings_are_flagged_against_uniform_ones() {
        let spec = DiffSpec::default();
        let mixed_vs_crlf = render_unified_diff("a\r\nb\n", "a\r\nb\r\n", "a", "b", &spec);
        assert!(mixed_vs_crlf.identical);
        assert!(mixed_vs_crlf.eol_changed);
        let mixed_vs_lf = render_unified_diff("a\r\nb\n", "a\nb\n", "a", "b", &spec);
        assert!(mixed_vs_lf.identical);
        assert!(mixed_vs_lf.eol_changed);
        let moved_crlf = render_unified_diff("a\r\nb\n", "a\nb\r\n", "a", "b", &spec);
        assert!(moved_crlf.identical);
        assert!(moved_crlf.eol_changed);
        let edited_mixed = render_unified_diff("a\r\nb\n", "a\r\nB\r\n", "a", "b", &spec);
        assert!(!edited_mixed.identical);
        assert!(edited_mixed.eol_changed);
    }
    #[test]
    fn same_line_endings_are_not_flagged() {
        let spec = DiffSpec::default();
        let same_bytes = render_unified_diff("a\r\nb\n", "a\r\nb\n", "a", "b", &spec);
        assert!(same_bytes.identical);
        assert!(!same_bytes.eol_changed);
        let lf_edit = render_unified_diff("a\nb\n", "a\nB\n", "a", "b", &spec);
        assert!(!lf_edit.identical);
        assert!(!lf_edit.eol_changed);
        let grown_line = render_unified_diff("a", "a\nb", "a", "b", &spec);
        assert!(!grown_line.eol_changed);
    }
    fn edit_spans(old: &str, changes: &[(usize, usize, &str)]) -> (String, Vec<DiffEditSpan>) {
        let mut new = String::new();
        let mut last = 0usize;
        let mut spans = Vec::new();
        for &(start, end, replacement) in changes {
            new.push_str(&old[last..start]);
            let new_start = new.len();
            new.push_str(replacement);
            spans.push(DiffEditSpan {
                old_start: start,
                old_end: end,
                new_start,
                new_end: new.len(),
            });
            last = end;
        }
        new.push_str(&old[last..]);
        (new, spans)
    }
    fn line_offsets(text: &str) -> Vec<usize> {
        let mut offsets = vec![0];
        for (index, byte) in text.bytes().enumerate() {
            if byte == b'\n' {
                offsets.push(index + 1);
            }
        }
        offsets
    }
    fn assert_span_matches(old: &str, changes: &[(usize, usize, &str)], context: usize) {
        let (new, spans) = edit_spans(old, changes);
        let spec = DiffSpec {
            context,
            ..DiffSpec::default()
        };
        let expected = render_unified_diff(old, &new, "a/f", "b/f", &spec);
        let actual = render_unified_diff_with_edits(old, &new, &spans, "a/f", "b/f", &spec)
            .unwrap_or_else(|| panic!("span diff fell back: old={old:?} changes={changes:?}"));
        let label = format!("old={old:?} changes={changes:?} context={context}");
        assert_eq!(actual.unified, expected.unified, "unified: {label}");
        assert_eq!(
            actual.insertions, expected.insertions,
            "insertions: {label}"
        );
        assert_eq!(actual.deletions, expected.deletions, "deletions: {label}");
        assert_eq!(actual.hunks, expected.hunks, "hunks: {label}");
        assert_eq!(actual.identical, expected.identical, "identical: {label}");
        assert_eq!(
            actual.eol_changed, expected.eol_changed,
            "eol_changed: {label}"
        );
    }
    fn replace_line(offsets: &[usize], line: usize, replacement: &str) -> (usize, usize, String) {
        (offsets[line], offsets[line + 1], replacement.to_string())
    }
    #[test]
    fn span_diff_matches_similar_across_hunks_and_contexts() {
        let mut old = String::new();
        for index in 0..20 {
            old.push_str(&format!("line-{index}\n"));
        }
        let offsets = line_offsets(&old);
        for (left, right) in [(1usize, 18usize), (2, 10), (1, 7), (0, 19)] {
            for context in [0usize, 1, 3, 10] {
                let changes = [
                    {
                        let (start, end, text) = replace_line(&offsets, left, "LEFT\n");
                        (start, end, Box::leak(text.into_boxed_str()) as &str)
                    },
                    {
                        let (start, end, text) = replace_line(&offsets, right, "RIGHT\n");
                        (start, end, Box::leak(text.into_boxed_str()) as &str)
                    },
                ];
                assert_span_matches(&old, &changes, context);
            }
        }
        // Exactly 2*context lines between changes stays one hunk; one more splits it.
        for context in [0usize, 1, 3] {
            let gap = context * 2;
            let left = 0usize;
            let right = left + gap + 1;
            let changes = [
                {
                    let (start, end, text) = replace_line(&offsets, left, "A\n");
                    (start, end, Box::leak(text.into_boxed_str()) as &str)
                },
                {
                    let (start, end, text) = replace_line(&offsets, right, "B\n");
                    (start, end, Box::leak(text.into_boxed_str()) as &str)
                },
            ];
            assert_span_matches(&old, &changes, context);
            let split_right = right + 1;
            let split = [changes[0], {
                let (start, end, text) = replace_line(&offsets, split_right, "B\n");
                (start, end, Box::leak(text.into_boxed_str()) as &str)
            }];
            assert_span_matches(&old, &split, context);
        }
    }
    #[test]
    fn span_diff_matches_similar_for_adjacent_and_multiline_edits() {
        let old = "alpha\nbeta\ngamma\ndelta\nepsilon\n";
        let offsets = line_offsets(old);
        let adjacent = [
            (offsets[1], offsets[2], "BETA\n"),
            (offsets[2], offsets[3], "GAMMA\n"),
        ];
        assert_span_matches(old, &adjacent, 3);
        let multiline = [(offsets[1], offsets[3], "beta-gamma\nsecond\n")];
        assert_span_matches(old, &multiline, 3);
        let two_lines_to_one = [
            (offsets[1], offsets[2], "b1\n"),
            (offsets[2], offsets[3], "b2\n"),
        ];
        assert_span_matches(old, &two_lines_to_one, 0);
        let split_inline = {
            let start = old.find("gamma").unwrap();
            (start, start + 5, "gam\nma")
        };
        assert_span_matches(old, &[split_inline], 3);
        let merge_lines = {
            let pos = old.find("\n").unwrap();
            (pos, pos + 1, " ")
        };
        assert_span_matches(old, &[merge_lines], 3);
        let partial = {
            let start = old.find("delta").unwrap();
            (start, start + 2, "DE")
        };
        assert_span_matches(old, &[partial], 3);
    }
    #[test]
    fn span_diff_matches_similar_for_insertions_and_deletions() {
        let old = "one\ntwo\nthree\nfour\n";
        let offsets = line_offsets(old);
        // Insertion at start, boundary, line and EOF; partial insertions at start, middle, end.
        assert_span_matches(old, &[(0, 0, "zero\n")], 3);
        assert_span_matches(old, &[(offsets[2], offsets[2], "inserted\n")], 3);
        assert_span_matches(old, &[(old.len(), old.len(), "five\n")], 3);
        assert_span_matches(old, &[(0, 0, "pre-")], 3);
        let mid = old.find("two").unwrap() + 1;
        assert_span_matches(old, &[(mid, mid, "X\nY")], 3);
        assert_span_matches(old, &[(old.len(), old.len(), "\nfive")], 3);
        // Deletions of line, lines, tail, partial text, and the entire content.
        assert_span_matches(old, &[(offsets[1], offsets[2], "")], 3);
        assert_span_matches(old, &[(offsets[1], offsets[3], "")], 3);
        assert_span_matches(old, &[(offsets[3], old.len(), "")], 3);
        let partial = {
            let start = old.find("three").unwrap();
            (start, start + 2, "")
        };
        assert_span_matches(old, &[partial], 3);
        assert_span_matches(old, &[(0, old.len(), "")], 3);
        let multiline_ins = [(offsets[1], offsets[1], "a\nb\n")];
        assert_span_matches(old, &multiline_ins, 0);
        // Empty old file gaining content.
        assert_span_matches("", &[(0, 0, "hello\nworld\n")], 3);
        assert_span_matches("", &[(0, 0, "hello")], 3);
        assert_span_matches("", &[(0, 0, "")], 3);
    }
    #[test]
    fn span_diff_matches_similar_for_crlf_and_missing_newlines() {
        let old = "a\r\nb\r\nc\r\n";
        let offsets = line_offsets(old);
        assert_span_matches(old, &[(offsets[1], offsets[2], "B\r\n")], 3);
        assert_span_matches(old, &[(offsets[0], offsets[0], "start\r\n")], 3);
        assert_span_matches(old, &[(offsets[1], offsets[3], "")], 3);
        let eol_only = [(offsets[1], offsets[2], "b\n")];
        assert_span_matches(old, &eol_only, 3);
        let whole = [(0, old.len(), "a\nb\nc\n")];
        assert_span_matches(old, &whole, 3);
        // Mixed line endings with a content edit keeps the folded output.
        let mixed = "x\r\ny\nz\r\n";
        let offsets = line_offsets(mixed);
        let edit = [(offsets[1], offsets[2], "Y\n")];
        assert_span_matches(mixed, &edit, 3);
        // Missing trailing newline variants.
        let unterminated = "a\nb\nc";
        let offsets = line_offsets(unterminated);
        let edit_last = {
            let start = unterminated.find('c').unwrap();
            (start, start + 1, "C")
        };
        assert_span_matches(unterminated, &[edit_last], 3);
        let add_newline = [(unterminated.len(), unterminated.len(), "\n")];
        assert_span_matches(unterminated, &add_newline, 3);
        let append_line = [(unterminated.len(), unterminated.len(), "\nd")];
        assert_span_matches(unterminated, &append_line, 3);
        let drop_newline = {
            let pos = unterminated.len();
            (pos, pos, "")
        };
        assert_span_matches(unterminated, &[drop_newline], 3);
        assert_span_matches("a\n", &[(1, 2, "")], 3);
        assert_span_matches("a\n", &[(2, 2, "b")], 3);
        assert_span_matches("a\nb\n", &[(offsets[1], offsets[1], "x")], 0);
    }
    #[test]
    fn span_diff_matches_similar_for_generated_unique_line_edits() {
        // Unique line contents leave one minimal line diff, so both engines must agree byte for byte.
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        for round in 0..300 {
            let eol = if round % 3 == 0 { "\r\n" } else { "\n" };
            let line_count = 1 + next(40);
            let mut old = String::new();
            for index in 0..line_count {
                old.push_str(&format!("line-{index}"));
                if index + 1 < line_count || round % 4 != 0 {
                    old.push_str(eol);
                }
            }
            let offsets = line_offsets(&old);
            let mut changes: Vec<(usize, usize, String)> = Vec::new();
            let mut line = next(4);
            while line < line_count {
                let start = offsets[line];
                let content_end = start + format!("line-{line}").len();
                let change = match next(5) {
                    // Token edit inside the line.
                    0 => (start + 5, content_end, format!("edit-{round}-{line}")),
                    // Whole-line replacement with two fresh lines.
                    1 => (
                        start,
                        content_end,
                        format!("new-{round}-{line}a{eol}new-{round}-{line}b"),
                    ),
                    // Line deletion (content and terminator).
                    2 if line + 1 < line_count => (start, offsets[line + 1], String::new()),
                    // Fresh line inserted before this one.
                    3 => (start, start, format!("ins-{round}-{line}{eol}")),
                    _ => (start, start + 4, format!("LINE{round}")),
                };
                changes.push(change);
                line += 1 + next(8);
            }
            let borrowed: Vec<(usize, usize, &str)> = changes
                .iter()
                .map(|(start, end, text)| (*start, *end, text.as_str()))
                .collect();
            assert_span_matches(&old, &borrowed, next(5));
        }
    }
    #[test]
    fn span_diff_returns_none_for_unsupported_or_invalid_inputs() {
        let old = "a\nb\n";
        let (new, spans) = edit_spans(old, &[(0, 1, "A")]);
        let ignored = DiffSpec {
            ignore_whitespace: true,
            ..DiffSpec::default()
        };
        assert!(render_unified_diff_with_edits(old, &new, &spans, "a", "b", &ignored).is_none());
        // Empty spans cannot explain a changed text.
        assert!(
            render_unified_diff_with_edits(old, &new, &[], "a", "b", &DiffSpec::default())
                .is_none()
        );
        // Overlapping and out-of-range spans are rejected.
        let overlap = [
            DiffEditSpan {
                old_start: 0,
                old_end: 2,
                new_start: 0,
                new_end: 1,
            },
            DiffEditSpan {
                old_start: 1,
                old_end: 3,
                new_start: 1,
                new_end: 2,
            },
        ];
        assert!(
            render_unified_diff_with_edits(old, "AAA", &overlap, "a", "b", &DiffSpec::default())
                .is_none()
        );
        let bad = [DiffEditSpan {
            old_start: 0,
            old_end: 99,
            new_start: 0,
            new_end: 1,
        }];
        assert!(
            render_unified_diff_with_edits(old, "X\nb\n", &bad, "a", "b", &DiffSpec::default())
                .is_none()
        );
        // Identical replacement spans are allowed and yield an identical summary.
        let (same_new, same_spans) = edit_spans(old, &[(0, 1, "a")]);
        assert_eq!(same_new, old);
        let summary = render_unified_diff_with_edits(
            old,
            &same_new,
            &same_spans,
            "a",
            "b",
            &DiffSpec::default(),
        )
        .unwrap();
        assert!(summary.identical);
        assert_eq!(summary.hunks, 0);
    }
    #[test]
    fn parses_algorithm_names() {
        assert_eq!(
            DiffAlgorithm::parse_name("Histogram").unwrap(),
            DiffAlgorithm::Histogram
        );
        assert!(DiffAlgorithm::parse_name("lcs").is_err());
    }
}

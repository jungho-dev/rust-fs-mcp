//! diff.rs
//! core::text::diff
//!
//! Shared unified-diff engine (similar) behind compare-two-files, dryRun previews, and replace-pattern-in-files.
//! Only LF ends a line; CRLF compares as LF so an EOL-only difference never floods every hunk, and eolChanged reports it instead.
//! The context radius is clamped to MAX_DIFF_CONTEXT so similar's hunk grouping cannot overflow.
//!

use similar::{Algorithm, DiffTag, TextDiff};
use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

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
#[derive(Clone, Debug)]
struct LineChange {
    old: Range<usize>,
    new: Range<usize>,
}
pub fn render_unified_diff(
    old: &str,
    new: &str,
    old_label: &str,
    new_label: &str,
    spec: &DiffSpec,
) -> DiffSummary {
    let old_lines: Vec<&str> = old.split_inclusive('\n').collect();
    let new_lines: Vec<&str> = new.split_inclusive('\n').collect();
    let changes = diff_line_ranges(&old_lines, &new_lines, spec, Instant::now() + spec.timeout);
    let (mut summary, _) =
        render_changes(&old_lines, &new_lines, &changes, old_label, new_label, spec);
    summary.eol_changed |= line_styles_differ(old, new);
    summary
}
// Compare keys: LF and CRLF drop out, an unterminated last line keeps an LF no other key can hold.
fn line_keys<'a>(lines: &[&'a str], ignore_whitespace: bool) -> Vec<Cow<'a, str>> {
    let mut keys = Vec::with_capacity(lines.len());
    for &line in lines {
        if !ignore_whitespace {
            keys.push(match split_line_ending(line) {
                (content, true) => Cow::Borrowed(content),
                (content, false) => Cow::Owned(format!("{content}\n")),
            });
            continue;
        }
        // git diff -b 규칙: 공백 연속은 하나로, 줄 끝 공백은 무시
        let mut key = String::with_capacity(line.len());
        let mut in_gap = false;
        for ch in line.chars() {
            if matches!(ch, ' ' | '\t' | '\r' | '\n') {
                in_gap = true;
                continue;
            }
            if in_gap {
                key.push(' ');
                in_gap = false;
            }
            key.push(ch);
        }
        keys.push(Cow::Owned(key));
    }
    keys
}
fn diff_line_ranges(
    old_lines: &[&str],
    new_lines: &[&str],
    spec: &DiffSpec,
    deadline: Instant,
) -> Vec<LineChange> {
    let old_keys = line_keys(old_lines, spec.ignore_whitespace);
    let new_keys = line_keys(new_lines, spec.ignore_whitespace);
    let old_slices: Vec<&str> = old_keys.iter().map(AsRef::as_ref).collect();
    let new_slices: Vec<&str> = new_keys.iter().map(AsRef::as_ref).collect();
    TextDiff::configure()
        .algorithm(spec.algorithm.engine())
        .deadline(deadline)
        .diff_slices(&old_slices, &new_slices)
        .ops()
        .iter()
        .filter(|op| op.tag() != DiffTag::Equal)
        .map(|op| LineChange {
            old: op.old_range(),
            new: op.new_range(),
        })
        .collect()
}
// The flag is false when a line outside every change differs by more than its line ending.
fn render_changes(
    old_lines: &[&str],
    new_lines: &[&str],
    changes: &[LineChange],
    old_label: &str,
    new_label: &str,
    spec: &DiffSpec,
) -> (DiffSummary, bool) {
    // 1. 변경 밖 줄 대조, 증감 집계
    let mut summary = DiffSummary {
        identical: changes.is_empty(),
        ..DiffSummary::default()
    };
    let mut gaps_match = true;
    let (mut old_at, mut new_at) = (0usize, 0usize);
    let end = LineChange {
        old: old_lines.len()..old_lines.len(),
        new: new_lines.len()..new_lines.len(),
    };
    for change in changes.iter().chain([&end]) {
        if change.old.start < old_at
            || change.new.start < new_at
            || change.old.start - old_at != change.new.start - new_at
        {
            return (summary, false);
        }
        let old_gap = &old_lines[old_at..change.old.start];
        let new_gap = &new_lines[new_at..change.new.start];
        for (left, right) in old_gap.iter().zip(new_gap) {
            if left == right {
                continue;
            }
            let (left_content, left_ended) = split_line_ending(left);
            let (right_content, right_ended) = split_line_ending(right);
            gaps_match &= left_content == right_content && left_ended == right_ended;
            summary.eol_changed |=
                left_ended && right_ended && left.ends_with("\r\n") != right.ends_with("\r\n");
        }
        summary.deletions += change.old.len();
        summary.insertions += change.new.len();
        old_at = change.old.end;
        new_at = change.new.end;
    }
    if changes.is_empty() {
        return (summary, gaps_match);
    }

    // 2. 문맥이 겹치는 변경끼리 hunk 묶음
    let context = spec.context.min(MAX_DIFF_CONTEXT);
    let mut groups: Vec<Range<usize>> = Vec::new();
    let mut group_start = 0usize;
    for index in 1..changes.len() {
        if changes[index].old.start - changes[index - 1].old.end > context * 2 {
            groups.push(group_start..index);
            group_start = index;
        }
    }
    groups.push(group_start..changes.len());
    summary.hunks = groups.len();

    // 3. hunk 출력 (공백 무시 모드의 문맥은 git 처럼 새 파일 줄)
    let unified = &mut summary.unified;
    unified.push_str(&format!("--- {old_label}\n+++ {new_label}\n"));
    for group in groups {
        let group_changes = &changes[group];
        let (Some(first), Some(last)) = (group_changes.first(), group_changes.last()) else {
            continue;
        };
        let lead = context.min(first.old.start);
        let tail = context.min(old_lines.len() - last.old.end);
        let (mut old_at, mut new_at) = (first.old.start - lead, first.new.start - lead);
        unified.push_str("@@ -");
        push_hunk_range(unified, old_at, last.old.end + tail);
        unified.push_str(" +");
        push_hunk_range(unified, new_at, last.new.end + tail);
        unified.push_str(" @@\n");
        let hunk_end = LineChange {
            old: last.old.end + tail..last.old.end + tail,
            new: last.new.end + tail..last.new.end + tail,
        };
        for change in group_changes.iter().chain([&hunk_end]) {
            let kept = if spec.ignore_whitespace {
                &new_lines[new_at..change.new.start]
            } else {
                &old_lines[old_at..change.old.start]
            };
            for line in kept {
                push_diff_line(unified, ' ', line);
            }
            for line in &old_lines[change.old.clone()] {
                push_diff_line(unified, '-', line);
            }
            for line in &new_lines[change.new.clone()] {
                push_diff_line(unified, '+', line);
            }
            old_at = change.old.end;
            new_at = change.new.end;
        }
    }
    (summary, gaps_match)
}
// 2b. Span-driven diff (replace-pattern-in-files large files) -----------------
// Edits are sorted non-overlapping spans mapping old bytes to replacement bytes in new.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DiffEditSpan {
    pub old_start: usize,
    pub old_end: usize,
    pub new_start: usize,
    pub new_end: usize,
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
// Map an old byte boundary to its new position: prefer_after also passes the insertions made right at it.
fn map_offset(edits: &[DiffEditSpan], offset: usize, prefer_after: bool) -> Option<usize> {
    let passed = edits.partition_point(|edit| {
        edit.old_end < offset
            || (edit.old_end == offset && (prefer_after || edit.old_start < offset))
    });
    if edits
        .get(passed)
        .is_some_and(|edit| edit.old_start < offset)
    {
        return None;
    }
    let (prev_old, prev_new) = match passed.checked_sub(1) {
        Some(before) => (edits[before].old_end, edits[before].new_end),
        None => (0, 0),
    };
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
    if old == new {
        return Some(DiffSummary {
            identical: true,
            ..DiffSummary::default()
        });
    }
    // A replacement equal to its match changes nothing and would only block a line boundary inside it.
    let edits: Vec<DiffEditSpan> = edits
        .iter()
        .filter(|edit| old[edit.old_start..edit.old_end] != new[edit.new_start..edit.new_end])
        .copied()
        .collect();
    let (old_lines, old_starts) = split_diff_lines(old);
    let (new_lines, new_starts) = split_diff_lines(new);
    // Per-edit line ranges, merged when touching; the flag holds while no edit adds or removes an LF.
    let mut ranges: Vec<(Range<usize>, bool)> = Vec::new();
    for edit in &edits {
        let new_slice = &new[edit.new_start..edit.new_end];
        let is_inline =
            !old[edit.old_start..edit.old_end].contains('\n') && !new_slice.contains('\n');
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
        if let Some((last, is_last_inline)) = ranges.last_mut()
            && range.start <= last.end
        {
            last.end = last.end.max(range.end);
            *is_last_inline &= is_inline;
            continue;
        }
        ranges.push((range, is_inline));
    }
    // Map merged old ranges to new line ranges, expanding the end when a consumed newline merges the next line.
    let mut blocks: Vec<(LineChange, bool)> = Vec::with_capacity(ranges.len());
    let mut pending = ranges.into_iter().peekable();
    while let Some((range, mut is_inline)) = pending.next() {
        let start_offset = if range.start == old_lines.len() {
            old.len()
        } else {
            *old_starts.get(range.start)?
        };
        let new_start_offset = map_offset(&edits, start_offset, false)?;
        if !is_new_line_boundary(new.as_bytes(), new_start_offset) {
            return None;
        }
        let mut end_line = range.end;
        let new_end_offset = loop {
            // 넓어진 끝이 다음 편집의 줄에 닿으면 한 블록
            while let Some((next, is_next_inline)) =
                pending.next_if(|(next, _)| next.start <= end_line)
            {
                end_line = end_line.max(next.end);
                is_inline &= is_next_inline;
            }
            let end_offset = if end_line == old_lines.len() {
                old.len()
            } else {
                *old_starts.get(end_line)?
            };
            let mapped = map_offset(&edits, end_offset, true)?;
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
        let block = LineChange {
            old: range.start..end_line,
            new: new_start..new_end,
        };
        blocks.push((block, is_inline));
    }
    // An edit can span lines it leaves alone, so diff the lines inside each block that has both sides.
    let deadline = Instant::now() + spec.timeout;
    let mut changes: Vec<LineChange> = Vec::with_capacity(blocks.len());
    for (block, is_inline) in blocks {
        // 줄 수가 그대로인 편집은 같은 순번 줄끼리 비교
        if block.old.len() == block.new.len() && (is_inline || block.old.len() == 1) {
            for (old_at, new_at) in block.old.zip(block.new) {
                if split_line_ending(old_lines[old_at]) == split_line_ending(new_lines[new_at]) {
                    continue;
                }
                if let Some(last) = changes.last_mut()
                    && last.old.end == old_at
                    && last.new.end == new_at
                {
                    last.old.end += 1;
                    last.new.end += 1;
                    continue;
                }
                changes.push(LineChange {
                    old: old_at..old_at + 1,
                    new: new_at..new_at + 1,
                });
            }
            continue;
        }
        if block.old.is_empty() || block.new.is_empty() {
            changes.push(block);
            continue;
        }
        let refined = diff_line_ranges(
            &old_lines[block.old.clone()],
            &new_lines[block.new.clone()],
            spec,
            deadline,
        );
        changes.extend(refined.into_iter().map(|change| LineChange {
            old: block.old.start + change.old.start..block.old.start + change.old.end,
            new: block.new.start + change.new.start..block.new.start + change.new.end,
        }));
    }
    let (mut summary, gaps_match) =
        render_changes(&old_lines, &new_lines, &changes, old_label, new_label, spec);
    summary.eol_changed |= line_styles_differ(old, new);
    gaps_match.then_some(summary)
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
fn line_styles_differ(old: &str, new: &str) -> bool {
    match (line_ending_style(old), line_ending_style(new)) {
        (Some(left), Some(right)) => left != right,
        _ => false,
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
    // fold 된 옛 글에 unified diff 를 적용해 새 글을 되살린다
    fn apply_unified(old: &str, unified: &str) -> String {
        let old_folded = old.replace("\r\n", "\n");
        let old_lines: Vec<&str> = old_folded.split_inclusive('\n').collect();
        let mut rebuilt = String::new();
        let mut old_at = 0usize;
        let mut patch = unified.split_inclusive('\n').skip(2).peekable();
        while let Some(header) = patch.next() {
            let parts: Vec<&str> = header.split(' ').collect();
            assert_eq!((parts[0], parts[3]), ("@@", "@@\n"), "{header:?}");
            let read_range = |text: &str| {
                let (start, len) = text[1..].split_once(',').unwrap_or((&text[1..], "1"));
                (
                    start.parse::<usize>().unwrap(),
                    len.parse::<usize>().unwrap(),
                )
            };
            let (old_start, mut old_left) = read_range(parts[1]);
            let (new_start, mut new_left) = read_range(parts[2]);
            let hunk_at = if old_left == 0 {
                old_start
            } else {
                old_start - 1
            };
            rebuilt.extend(old_lines[old_at..hunk_at].iter().copied());
            old_at = hunk_at;
            let new_at = if new_left == 0 {
                new_start
            } else {
                new_start - 1
            };
            assert_eq!(rebuilt.split_inclusive('\n').count(), new_at, "{header:?}");
            while old_left + new_left > 0 {
                let line = patch.next().unwrap();
                let mut body = &line[1..];
                if patch
                    .next_if_eq(&"\\ No newline at end of file\n")
                    .is_some()
                {
                    body = body.strip_suffix('\n').unwrap();
                }
                if !line.starts_with('+') {
                    assert_eq!(old_lines[old_at], body);
                    old_at += 1;
                    old_left -= 1;
                }
                if !line.starts_with('-') {
                    rebuilt.push_str(body);
                    new_left -= 1;
                }
            }
        }
        rebuilt.extend(old_lines[old_at..].iter().copied());
        rebuilt
    }
    fn next_random(seed: &mut u64, bound: usize) -> usize {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        (*seed % bound as u64) as usize
    }
    #[test]
    fn random_edits_rebuild_the_new_text_for_every_line_ending() {
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let styles: [&[&str]; 4] = [&["\n"], &["\r\n"], &["\r"], &["\n", "\r\n", "\r", "\r\r\n"]];
        for round in 0..1_600 {
            // 마지막 16회는 512 KB 초과
            let is_large = round >= 1_584;
            let endings = styles[round % 4];
            let line_count = if is_large {
                24_000
            } else {
                next_random(&mut seed, 30)
            };
            let filler = if is_large {
                "0123456789abcdef-가나"
            } else {
                ""
            };
            let mut old = String::new();
            for _ in 0..line_count {
                let word = next_random(&mut seed, if is_large { 5_000 } else { 6 });
                old.push_str(&format!("w{word}{filler}"));
                old.push_str(endings[next_random(&mut seed, endings.len())]);
            }
            if round % 3 == 0 {
                old.push_str("tail");
            }
            assert!(!is_large || old.len() > 512 * 1024);

            // 임의 바이트 위치 편집 (CR 과 LF 사이 포함)
            let mut changes: Vec<(usize, usize, String)> = Vec::new();
            let mut at = next_random(&mut seed, 12);
            while at <= old.len() && changes.len() < 40 {
                let reach = match next_random(&mut seed, 12) {
                    0 => old.len() - at,
                    size => size - 1,
                };
                let mut start = at.min(old.len());
                let mut end = (start + reach).min(old.len());
                while !old.is_char_boundary(start) {
                    start += 1;
                }
                end = end.max(start);
                while !old.is_char_boundary(end) {
                    end += 1;
                }
                let ending = endings[next_random(&mut seed, endings.len())];
                let text = match next_random(&mut seed, 5) {
                    0 => String::new(),
                    1 => ending.to_string(),
                    2 => format!("w1{ending}new{ending}"),
                    3 => old[start..end].replacen("w1", "W1", 1),
                    _ => "x".to_string(),
                };
                changes.push((start, end, text));
                let step = if is_large { 60_000 } else { 40 };
                at = end + next_random(&mut seed, step);
            }
            let borrowed: Vec<(usize, usize, &str)> = changes
                .iter()
                .map(|(start, end, text)| (*start, *end, text.as_str()))
                .collect();
            let (new, spans) = edit_spans(&old, &borrowed);
            let spec = DiffSpec {
                context: next_random(&mut seed, 5),
                ..DiffSpec::default()
            };
            let full = render_unified_diff(&old, &new, "a", "b", &spec);
            let spanned = render_unified_diff_with_edits(&old, &new, &spans, "a", "b", &spec);
            let new_folded = new.replace("\r\n", "\n");
            for summary in [Some(&full), spanned.as_ref()].into_iter().flatten() {
                assert!(
                    apply_unified(&old, &summary.unified) == new_folded,
                    "round {round}: {:?}",
                    changes.iter().take(5).collect::<Vec<_>>()
                );
                assert_eq!(summary.identical, summary.unified.is_empty());
                let count_tag = |tag: char| {
                    let body = summary.unified.split('\n').skip(2);
                    body.filter(|line| line.starts_with(tag)).count()
                };
                assert_eq!(count_tag('-'), summary.deletions, "round {round}");
                assert_eq!(count_tag('+'), summary.insertions, "round {round}");
                let styles = (line_ending_style(&old), line_ending_style(&new));
                let is_uniform = styles.0 == styles.1 && styles.0 != Some("mixed");
                assert!(!(is_uniform && summary.eol_changed), "round {round}");
                assert!(
                    summary.eol_changed
                        || styles.0.is_none()
                        || styles.1.is_none()
                        || styles.0 == styles.1,
                    "round {round}"
                );
            }
            assert!(
                spanned.is_some(),
                "round {round} fell back: {:?}",
                changes.iter().take(9).collect::<Vec<_>>()
            );
        }
    }
    #[test]
    fn lone_cr_stays_inside_its_line() {
        let spec = DiffSpec::default();
        let summary =
            render_unified_diff("a\rb\rc\nold\nz\n", "a\rb\rc\nnew\nz\n", "a", "b", &spec);
        assert_eq!(
            summary.unified,
            "--- a\n+++ b\n@@ -1,3 +1,3 @@\n a\rb\rc\n-old\n+new\n z\n"
        );
        let open_end = render_unified_diff("a\nb\r", "a\nc\r", "a", "b", &spec);
        assert_eq!(
            open_end.unified,
            "--- a\n+++ b\n@@ -1,2 +1,2 @@\n a\n-b\r\n\\ No newline at end of file\n+c\r\n\\ No newline at end of file\n"
        );
    }
    #[test]
    fn whole_file_span_reports_only_the_changed_lines() {
        let mut old = String::new();
        for index in 0..17_001 {
            old.push_str(&format!("line-{index}: some text to pass 512 KB\r\n"));
        }
        let mut new = old.replace("line-9000:", "LINE-9000:");
        let whole = |new: &str| {
            [DiffEditSpan {
                old_start: 0,
                old_end: old.len(),
                new_start: 0,
                new_end: new.len(),
            }]
        };
        let spec = DiffSpec::default();
        let render = |new: &str| {
            render_unified_diff_with_edits(&old, new, &whole(new), "a", "b", &spec).unwrap()
        };
        let one_line = render(&new);
        assert_eq!((one_line.insertions, one_line.deletions), (1, 1));
        assert_eq!(
            one_line.unified,
            render_unified_diff(&old, &new, "a", "b", &spec).unified
        );
        new = new.replace("line-3:", "LINE-3:");
        let two_lines = render(&new);
        assert_eq!((two_lines.insertions, two_lines.deletions), (2, 2));
        assert_eq!(two_lines.hunks, 2);
    }
    #[test]
    fn ending_flip_beside_a_content_edit_is_flagged() {
        let old = "a\r\nb\nc\n";
        let new = "a\nb\r\nC\n";
        let summary = render_unified_diff(old, new, "a", "b", &DiffSpec::default());
        assert_eq!((summary.insertions, summary.deletions), (1, 1));
        assert!(summary.eol_changed);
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

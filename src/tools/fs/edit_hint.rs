//! edit_hint.rs
//! tools::fs::edit_hint
//!
//! Not-found hint of replace-text-block: the nearest text in the file, what differs, and a range for edit-lines-by-number.
//! The search is approximate substring matching (Myers bit-parallel blocks with an Ukkonen cutoff) over characters.
//! Each whitespace run counts as one space, so indentation never hides a typo.
//! The hint stays on one line because batch summaries fold newlines; file text is quoted as a JSON string.
//!

use super::shared::window_line_count;
use serde_json::Value;
use similar::{Algorithm, DiffOp, capture_diff_slices_deadline};
use std::borrow::Cow;
use std::ops::Range;
use std::time::{Duration, Instant};

// 1. Limits -------------------------------------------------------------------
pub(super) const HINT_TIME_LIMIT: Duration = Duration::from_millis(40);
const MAX_PATTERN_CHARS: usize = 6_000;
const MAX_PLACES: usize = 5;
const MAX_SHOWN_BYTES: usize = 1_200;
const SEED_FILE_BYTES: usize = 1 << 20;
const MAX_SEED_HITS: usize = 2_000;

// 2. Hint text ----------------------------------------------------------------
pub(super) fn describe_missing_old(text: &str, old: &str, new: &str, limit: Duration) -> String {
    let deadline = Instant::now() + limit;
    let text: Cow<str> = if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    };
    let text = text.as_ref();
    let old = old.replace("\r\n", "\n");
    let new = new.replace("\r\n", "\n");
    let line_at =
        |offset: usize| memchr::memchr_iter(b'\n', &text.as_bytes()[..offset]).count() + 1;
    let span_label = |span: &Range<usize>| {
        let (first, last) = (line_at(span.start), line_at(span.end));
        if first == last {
            format!("line {first}")
        } else {
            format!("lines {first}-{last}")
        }
    };
    let clip = |shown: &str| {
        let mut kept: String = shown.chars().take(80).collect();
        if kept.len() < shown.len() {
            kept.push_str("...");
        }
        Value::from(kept).to_string()
    };

    let stop_note = |offset: usize| {
        format!(
            " (search stopped at its {} ms limit, line {} of {})",
            limit.as_millis(),
            line_at(offset),
            window_line_count(text)
        )
    };

    // 1. 최근접 위치 검색
    let near = find_near_text(text, &old, deadline);
    let caution = near.stopped.map_or_else(String::new, stop_note);

    // 2. 같은 거리는 공백까지 같은 곳 우선
    let diff_deadline = deadline.max(Instant::now() + Duration::from_millis(5));
    let mut candidates: Vec<Candidate> = near
        .places
        .iter()
        .map(|core| compare_place(text, &old, core.clone(), diff_deadline))
        .collect();
    let mut total = near.total;
    if total == candidates.len() && candidates.iter().any(|found| found.same_spacing) {
        candidates.retain(|found| found.same_spacing);
        total = candidates.len();
    }

    // 3. new_string 기존재
    let mut hint = String::new();
    if near.distance > 0
        && !new.is_empty()
        && let Some(found) = text.find(&new)
    {
        hint = format!("; new_string is already present at line {}", line_at(found));
        let applied = candidates.first().is_some_and(|place| {
            text[place.lines.clone()].contains(&new) || new.contains(&text[place.core.clone()])
        });
        if applied && !old.contains(&new) {
            return hint;
        }
    }

    // 4. 근접 위치 없음
    let Some(place) = candidates.first() else {
        if near.stopped.is_some() {
            return format!("{hint}; no similar text found{caution}");
        }
        let first_line = old.trim_start().lines().next().unwrap_or_default();
        if first_line.chars().count() >= 4 && first_line.len() < old.trim().len() {
            let start = find_near_text(text, first_line, deadline);
            let caution = start.stopped.map_or_else(String::new, stop_note);
            let spots: Vec<String> = start
                .places
                .iter()
                .map(|core| {
                    let line_text = text[core.start..].lines().next().unwrap_or_default();
                    format!("line {} {}", line_at(core.start), clip(line_text))
                })
                .collect();
            if !spots.is_empty() {
                return format!(
                    "{hint}; no similar text for the whole old_string, only its first line is near {}{}{caution}",
                    spots.join(", "),
                    if start.total > spots.len() {
                        ", ..."
                    } else {
                        ""
                    }
                );
            }
            return format!("{hint}; no similar line found{caution}");
        }
        return format!("{hint}; no similar line found");
    };
    let differing = if total > 1 {
        near.distance
    } else {
        place.differing
    };
    let amount = match differing {
        0 => "only whitespace differs".to_string(),
        1 => "1 character differs".to_string(),
        count => format!("{count} characters differ"),
    };

    // 5. 동일 거리 다수
    if total > 1 {
        let spots: Vec<String> = candidates
            .iter()
            .map(|found| {
                let shown = clip(&text[found.core.clone()]);
                format!("{} {shown}", span_label(&found.core))
            })
            .collect();
        return format!(
            "{hint}; ambiguous: {total} places are equally near, {amount}{caution}: {}{}; choose one and use edit-lines-by-number with its line range",
            spots.join(", "),
            if total > spots.len() { ", ..." } else { "" }
        );
    }

    // 6. 단일 위치와 차이
    let (first, last) = (line_at(place.core.start), line_at(place.core.end));
    if near.distance == 0 {
        hint.push_str(&format!(
            "; lines {first}-{last} match except for whitespace{caution}"
        ));
    } else {
        hint.push_str(&format!(
            "; closest text is {}, {amount}{caution}",
            span_label(&place.core)
        ));
    }
    for (offset, in_file, in_old) in place.fragments.iter().take(4) {
        hint.push_str(&format!(
            "; line {} has {in_file} where old_string has {in_old}",
            line_at(*offset)
        ));
    }
    if place.fragments.len() > 4 {
        hint.push_str(&format!("; {} more differences", place.fragments.len() - 4));
    }

    // 7. 재시도 범위
    let whole = place.region.start == place.lines.start
        && text[place.region.clone()].trim_end_matches('\n').len()
            == text[place.lines.clone()].len()
        && place.region.end <= place.lines.end + 1
        && !new.is_empty()
        && old.ends_with('\n') == new.ends_with('\n');
    let shown_lines = &text[place.lines.clone()];
    let shown_region = &text[place.region.clone()];
    if shown_lines.len() > MAX_SHOWN_BYTES && shown_region.len() <= MAX_SHOWN_BYTES {
        hint.push_str(&format!(
            "; the file has {}; retry replace-text-block with it as old_string",
            Value::from(shown_region)
        ));
        return hint;
    }
    let call = format!(
        "edit-lines-by-number start_line:{first} end_line:{last} expected_lines:{}",
        window_line_count(text)
    );
    if shown_lines.len() <= MAX_SHOWN_BYTES {
        hint.push_str(&format!(
            "; {} in full: {}",
            span_label(&place.core),
            Value::from(shown_lines)
        ));
    }
    hint.push_str(&if whole {
        format!("; retry {call} with new_string, corrected the same way, as replacement")
    } else if shown_lines.len() <= MAX_SHOWN_BYTES {
        format!("; retry {call} with these full lines, changed, as replacement")
    } else {
        format!(
            "; read these lines, then retry {call} with the full lines, changed, as replacement"
        )
    });
    hint
}
// 3. Candidate comparison -----------------------------------------------------
struct Candidate {
    core: Range<usize>,
    region: Range<usize>,
    lines: Range<usize>,
    same_spacing: bool,
    differing: usize,
    fragments: Vec<(usize, String, String)>,
}
fn compare_place(text: &str, old: &str, core: Range<usize>, deadline: Instant) -> Candidate {
    // 1. old_string 앞뒤 공백에 대응하는 범위
    let head = &old[..old.len() - old.trim_start().len()];
    let tail = &old[old.trim_end().len()..];
    let mut region = core.clone();
    let mut breaks = head.matches('\n').count();
    for (offset, ch) in text[..core.start].char_indices().rev() {
        if head.is_empty() || !ch.is_whitespace() || (ch == '\n' && breaks == 0) {
            break;
        }
        breaks -= usize::from(ch == '\n');
        region.start = offset;
    }
    breaks = tail.matches('\n').count();
    for ch in text[core.end..].chars() {
        // 마지막 줄바꿈 뒤 들여쓰기 제외
        let past_tail = breaks == 0 && (ch == '\n' || tail.ends_with('\n'));
        if tail.is_empty() || !ch.is_whitespace() || past_tail {
            break;
        }
        breaks -= usize::from(ch == '\n');
        region.end += ch.len_utf8();
    }
    let line_start = text[..core.start].rfind('\n').map_or(0, |found| found + 1);
    let line_end = text[core.end..]
        .find('\n')
        .map_or(text.len(), |found| core.end + found);

    // 2. 문자 차이, 한 단어 안의 차이는 병합
    let old_chars: Vec<char> = old.chars().collect();
    let file_chars: Vec<char> = text[region.clone()].chars().collect();
    let same_spacing = old_chars
        .iter()
        .filter(|ch| ch.is_whitespace())
        .eq(file_chars.iter().filter(|ch| ch.is_whitespace()));
    let ops =
        capture_diff_slices_deadline(Algorithm::Myers, &old_chars, &file_chars, Some(deadline));
    let mut differing = 0;
    let mut hunks: Vec<(Range<usize>, Range<usize>)> = Vec::new();
    for op in &ops {
        if matches!(op, DiffOp::Equal { .. }) {
            continue;
        }
        let (in_old, in_file) = (op.old_range(), op.new_range());
        differing += in_old.len().max(in_file.len());
        if let Some((last_old, last_file)) = hunks.last_mut()
            && in_old.start - last_old.end <= 6
            && !old_chars[last_old.end..in_old.start]
                .iter()
                .any(|ch| ch.is_whitespace())
        {
            last_old.end = in_old.end;
            last_file.end = in_file.end;
            continue;
        }
        hunks.push((in_old, in_file));
    }

    // 3. 차이 주변 단어
    let quote = |chars: &[char]| {
        let kept: String = chars.iter().take(60).collect();
        format!("{kept:?}{}", if chars.len() > 60 { "..." } else { "" })
    };
    let fragments = hunks
        .into_iter()
        .map(|(in_old, in_file)| {
            let before = old_chars[..in_old.start]
                .iter()
                .rev()
                .zip(file_chars[..in_file.start].iter().rev())
                .take(8)
                .take_while(|(left, right)| left == right && !left.is_whitespace())
                .count();
            let after = old_chars[in_old.end..]
                .iter()
                .zip(&file_chars[in_file.end..])
                .take(8)
                .take_while(|(left, right)| left == right && !left.is_whitespace())
                .count();
            let skipped: usize = file_chars[..in_file.start]
                .iter()
                .map(|ch| ch.len_utf8())
                .sum();
            (
                region.start + skipped,
                quote(&file_chars[in_file.start - before..in_file.end + after]),
                quote(&old_chars[in_old.start - before..in_old.end + after]),
            )
        })
        .collect();
    Candidate {
        core,
        region,
        lines: line_start..line_end,
        same_spacing,
        differing,
        fragments,
    }
}
// 4. Approximate substring search ---------------------------------------------
struct NearText {
    distance: usize,
    places: Vec<Range<usize>>,
    total: usize,
    stopped: Option<usize>,
}
fn find_near_text(text: &str, wanted: &str, deadline: Instant) -> NearText {
    // 1. 공백 묶음 하나로 접은 패턴
    let words: Vec<&str> = wanted.split_whitespace().collect();
    let pattern: Vec<char> = words.join(" ").chars().collect();
    if pattern.is_empty() || pattern.len() > MAX_PATTERN_CHARS {
        return NearText {
            distance: usize::MAX,
            places: Vec::new(),
            total: 0,
            stopped: None,
        };
    }

    // 2. 큰 파일은 조각 일치 주변 먼저
    let ceiling = pattern.len() * 3 / 10;
    let windows = if text.len() > SEED_FILE_BYTES {
        find_seed_windows(text, wanted.trim())
    } else {
        Vec::new()
    };
    let seeded = windows.into_iter().flat_map(|window| {
        // 창 사이를 잇는 일치 차단
        let gap = std::iter::repeat_n((window.end, char::MAX), 3);
        text[window.clone()]
            .char_indices()
            .map(move |(offset, ch)| (window.start + offset + ch.len_utf8(), ch))
            .chain(gap)
    });
    let mut ends = scan_chars(seeded, &pattern, ceiling.min(2), false, deadline);

    // 3. 전체 검색, 허용 거리 단계 확대
    let mut limit = ceiling.min(24);
    while ends.total == 0 && ends.stopped.is_none() {
        let forward = text
            .char_indices()
            .map(|(offset, ch)| (offset + ch.len_utf8(), ch));
        ends = scan_chars(forward, &pattern, limit, false, deadline);
        if limit == ceiling {
            break;
        }
        limit = (limit * 4).min(ceiling);
    }

    // 4. 역방향 검색으로 시작 위치 확정
    let reversed: Vec<char> = pattern.iter().rev().copied().collect();
    let places = ends
        .boundaries
        .iter()
        .filter_map(|end| {
            let backward = text[..*end].char_indices().rev();
            let scan = scan_chars(backward, &reversed, ends.distance, true, deadline);
            scan.boundaries.first().map(|start| *start..*end)
        })
        .collect();
    NearText {
        distance: ends.distance,
        places,
        total: ends.total,
        stopped: ends.stopped,
    }
}
// 5. Seed windows -------------------------------------------------------------
// - two edits leave one of three pieces intact
fn find_seed_windows(text: &str, wanted: &str) -> Vec<Range<usize>> {
    // 1. 세 조각 (짧은 조각은 흔해서 제외)
    let length = wanted.chars().count();
    if length < 24 {
        return Vec::new();
    }
    let mut cuts: Vec<usize> = wanted
        .char_indices()
        .step_by(length.div_ceil(3))
        .map(|(offset, _)| offset)
        .collect();
    cuts.push(wanted.len());

    // 2. 조각이 놓인 위치의 전체 범위, 양끝 2자 여유
    let mut windows = Vec::new();
    for cut in cuts.windows(2) {
        // memmem 의 벡터 검색 상한 32바이트
        let piece = &wanted.as_bytes()[cut[0]..cut[1].min(cut[0] + 32)];
        for hit in memchr::memmem::find_iter(text.as_bytes(), piece) {
            if windows.len() == MAX_SEED_HITS {
                return Vec::new();
            }
            let start = text.floor_char_boundary(hit.saturating_sub(cut[0] + 8));
            let end = text.ceil_char_boundary(hit + wanted.len() - cut[0] + 8);
            windows.push(start..end);
        }
    }

    // 3. 겹친 범위 병합
    windows.sort_unstable_by_key(|window| window.start);
    windows.dedup_by(|next, kept| {
        let overlaps = next.start <= kept.end;
        if overlaps {
            kept.end = kept.end.max(next.end);
        }
        overlaps
    });
    windows
}
// 6. Bit-parallel scan --------------------------------------------------------
// - Myers 1999 blocks, Ukkonen cutoff as in edlib
struct Scan {
    distance: usize,
    boundaries: Vec<usize>,
    total: usize,
    stopped: Option<usize>,
}
struct Block {
    up: u64,
    down: u64,
    score: usize,
    rows: usize,
}
fn scan_chars(
    chars: impl Iterator<Item = (usize, char)>,
    pattern: &[char],
    limit: usize,
    anchored: bool,
    deadline: Instant,
) -> Scan {
    // 1. 문자별 일치 비트표 (0번은 패턴에 없는 문자)
    let block_count = pattern.len().div_ceil(64);
    let mut classes = vec![0u16; char::MAX as usize + 1];
    let mut match_bits = vec![0u64; block_count];
    for (row, ch) in pattern.iter().enumerate() {
        let class = &mut classes[*ch as usize];
        if *class == 0 {
            *class = (match_bits.len() / block_count) as u16;
            match_bits.resize(match_bits.len() + block_count, 0);
        }
        match_bits[usize::from(*class) * block_count + row / 64] |= 1 << (row % 64);
    }

    // 2. 첫 열
    let mut blocks: Vec<Block> = (0..block_count)
        .map(|index| {
            let bottom = pattern.len().min((index + 1) * 64);
            Block {
                up: u64::MAX,
                down: 0,
                score: bottom,
                rows: bottom - index * 64,
            }
        })
        .collect();
    let advance = |block: &mut Block, matched: u64, carry: isize| -> isize {
        let carry_down = u64::from(carry < 0);
        let vertical = matched | block.down;
        let matched = matched | carry_down;
        let horizontal = ((matched & block.up).wrapping_add(block.up) ^ block.up) | matched;
        let mut plus = block.down | !(horizontal | block.up);
        let mut minus = block.up & horizontal;
        let shift = block.rows - 1;
        let carry_out = (plus >> shift & 1) as isize - (minus >> shift & 1) as isize;
        plus = plus << 1 | u64::from(carry > 0);
        minus = minus << 1 | carry_down;
        block.up = minus | !(vertical | plus);
        block.down = plus & vertical;
        block.score = block.score.wrapping_add_signed(carry_out);
        carry_out
    };

    // 3. 열 단위 진행
    let mut found = Scan {
        distance: usize::MAX,
        boundaries: Vec::new(),
        total: 0,
        stopped: None,
    };
    let mut limit = limit;
    let mut active = (limit + 1).div_ceil(64).min(block_count);
    let mut column = 0;
    let mut after_space = false;
    let (mut last_column, mut last_rank) = (0, 0);
    for (boundary, ch) in chars {
        let is_space = ch.is_whitespace();
        if is_space && after_space {
            continue;
        }
        after_space = is_space;
        column += 1;
        if anchored && column > pattern.len() + limit {
            break;
        }
        if column % 8_192 == 0 && Instant::now() > deadline {
            found.stopped = Some(boundary);
            break;
        }
        let class = usize::from(classes[if is_space { ' ' } else { ch } as usize]);
        let matched = &match_bits[class * block_count..][..block_count];
        let mut carry = isize::from(anchored);
        for (block, bits) in blocks[..active].iter_mut().zip(matched) {
            carry = advance(block, *bits, carry);
        }

        // 4. 활성 블록 조정
        let bottom = blocks[active - 1].score.wrapping_add_signed(-carry);
        if active < block_count && bottom <= limit && (matched[active] & 1 == 1 || carry < 0) {
            let block = &mut blocks[active];
            block.up = u64::MAX;
            block.down = 0;
            block.score = bottom + block.rows;
            advance(block, matched[active], carry);
            active += 1;
        } else {
            while active > 1 && blocks[active - 1].score >= limit + blocks[active - 1].rows {
                active -= 1;
            }
        }
        let distance = blocks[active - 1].score;
        if active < block_count || distance > limit {
            continue;
        }

        // 5. 끝 위치 기록, 이어진 끝은 한 곳
        if distance < found.distance {
            found.distance = distance;
            found.boundaries.clear();
            found.total = 0;
            limit = distance;
        }
        let rank = u8::from(!is_space) + u8::from(pattern.last() == Some(&ch));
        let joined = found.total > 0 && column - last_column <= distance;
        last_column = column;
        if !joined {
            found.total += 1;
            last_rank = rank;
            if found.total <= MAX_PLACES {
                found.boundaries.push(boundary);
            }
            continue;
        }
        if rank >= last_rank && found.total <= MAX_PLACES {
            last_rank = rank;
            found.boundaries[found.total - 1] = boundary;
        }
    }
    found
}
#[cfg(test)]
mod tests {
    use super::super::edit::{edit_item, handle_edit_lines_by_number};
    use super::super::make_temp_dir;
    use super::*;
    use serde_json::json;

    fn hint(text: &str, old: &str, new: &str) -> String {
        describe_missing_old(text, old, new, Duration::from_secs(10))
    }
    // 제시된 범위와 본문으로 edit-lines-by-number 재시도
    fn retry_from_hint(file: &str, old: &str, new: &str, wrong: &str, right: &str) -> String {
        let dir = make_temp_dir("rust-fs-mcp-edit-hint");
        let path = dir.join("sample.txt");
        std::fs::write(&path, file).unwrap();
        let missed = edit_item(&json!({
            "file_path": path.display().to_string(), "old_string": old, "new_string": new
        }));
        assert!(missed.is_error, "{missed:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), file);
        let shown = missed.content[0]["text"].as_str().unwrap();
        assert!(!shown.contains('\n'), "{shown}");
        let number = |key: &str| -> u64 {
            let digits = shown.split(key).nth(1).unwrap();
            digits.split(' ').next().unwrap().parse().unwrap()
        };
        let quoted = shown.split(" in full: ").nth(1).unwrap();
        let lines: String = serde_json::Deserializer::from_str(quoted)
            .into_iter()
            .next()
            .unwrap()
            .unwrap();
        assert!(lines.contains(wrong), "{lines}");
        let applied = handle_edit_lines_by_number(&json!({ "items": [{
            "file_path": path.display().to_string(),
            "start_line": number("start_line:"),
            "end_line": number("end_line:"),
            "expected_lines": number("expected_lines:"),
            "replacement": lines.replace(wrong, right)
        }] }));
        assert!(!applied.is_error, "{applied:?}");
        let written = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        written
    }

    #[test]
    fn korean_typos_name_the_word_and_the_range() {
        let text = "머리말\n작업을 완료하겠습니다.\n끝\n";
        let cases = [
            ("작업을 완료하곘습니다.", "완료하곘습니다."),
            ("작업을 완료하습니다.", "완료하습니다."),
            ("작업을 완료하겠겠습니다.", "완료하겠겠습니다."),
        ];
        for (old, word) in cases {
            assert_eq!(
                hint(text, old, "새 문장"),
                format!(
                    "; closest text is line 2, 1 character differs; line 2 has \"완료하겠습니다.\" where old_string has {word:?}; line 2 in full: \"작업을 완료하겠습니다.\"; retry edit-lines-by-number start_line:2 end_line:2 expected_lines:3 with new_string, corrected the same way, as replacement"
                )
            );
        }
    }
    #[test]
    fn suggested_range_and_text_apply_as_shown() {
        let written = retry_from_hint(
            "하나\n  둘째 줄입니다\n  셋째 줄입니다\n넷\n",
            "둘째 줄임니다\n  셋째",
            "X",
            "둘째 줄입니다\n  셋째",
            "X",
        );
        assert_eq!(written, "하나\n  X 줄입니다\n넷\n");

        let written = retry_from_hint(
            "a\r\n값을 저장한다\r\n값을 읽는다\r\nb",
            "값을 저장헌다\n값을 읽는다",
            "X",
            "값을 저장한다\n값을 읽는다",
            "X\nY",
        );
        assert_eq!(written, "a\r\nX\r\nY\r\nb");
    }
    #[test]
    fn match_inside_an_oversized_line_offers_exact_old_string() {
        let filler = "abcdefgh ".repeat(400);
        let text = format!("first\n{filler}const limit = 100;{filler}\nlast\n");
        let shown = hint(&text, "const limlt = 100;", "const limit = 200;");
        assert!(
            shown.ends_with(
                "; the file has \"const limit = 100;\"; retry replace-text-block with it as old_string"
            ),
            "{shown}"
        );
        assert!(shown.contains("closest text is line 2"), "{shown}");
        assert!(shown.len() < 400, "{shown}");
    }
    #[test]
    fn equally_near_places_are_ambiguous() {
        let text = "let alpha = 1;\nkeep\nlet alphb = 1;\n";
        assert_eq!(
            hint(text, "let alphc = 1;", "zzz"),
            "; ambiguous: 2 places are equally near, 1 character differs: line 1 \"let alpha = 1;\", line 3 \"let alphb = 1;\"; choose one and use edit-lines-by-number with its line range"
        );
        let shown = hint(&"value = 1\n".repeat(40), "valve = 1", "zzz");
        assert!(
            shown.starts_with("; ambiguous: 40 places are equally near"),
            "{shown}"
        );
        assert!(!shown.contains("start_line"), "{shown}");
        let shown = hint("  run(one);\n    run(one);\n", "\trun(one);", "zzz");
        assert!(
            shown.starts_with("; ambiguous: 2 places are equally near, only whitespace differs: "),
            "{shown}"
        );
        // 차이 계산 모양이 달라도 같은 거리
        let shown = hint(
            "total = abxy + 10;\ntotal = bacd + 10;\n",
            "total = abcd + 10;",
            "zzz",
        );
        assert!(
            shown.starts_with("; ambiguous: 2 places are equally near, 2 characters differ: "),
            "{shown}"
        );
        // 들여쓰기까지 같은 곳이 우선
        let shown = hint(
            "  let a = 10;\n      let a = 10;\n",
            "\n      let a = 11;",
            "zzz",
        );
        assert!(shown.contains("closest text is line 2"), "{shown}");
    }
    #[test]
    fn tab_against_spaces_is_a_whitespace_match_with_a_range() {
        let shown = hint(
            "fn a() {\n    call(one);\n}\n",
            "\tcall(one);",
            "\tcall(two);",
        );
        assert!(
            shown.starts_with(
                "; lines 2-2 match except for whitespace; line 2 has \"    call(one\" where old_string has \"\\tcall(one\""
            ),
            "{shown}"
        );
        assert!(shown.contains("start_line:2 end_line:2"), "{shown}");
    }
    #[test]
    fn applied_edit_is_not_offered_again() {
        assert_eq!(
            hint("let x = 2;\nend\n", "let x = 1;", "let x = 2;"),
            "; new_string is already present at line 1"
        );
        // 삭제 편집은 기존재로 끝내지 않음
        let shown = hint("alpha bravo charlie\n", "alpha bravp charlie", "alpha");
        assert!(shown.contains("closest text is line 1"), "{shown}");
    }
    #[test]
    fn changed_block_still_names_its_first_line() {
        let shown = hint(
            "intro\nfn render(page: &Page) {\n    draw();\n}\n",
            "fn render(page: &Page) {\n    let total = compute_everything(page);\n    print(total);",
            "zzz",
        );
        assert_eq!(
            shown,
            "; no similar text for the whole old_string, only its first line is near line 2 \"fn render(page: &Page) {\""
        );
    }
    #[test]
    fn boundary_inputs_end_without_a_range() {
        let long_old = format!("open the page\n{}", "body text ".repeat(700));
        let cases = [
            ("", "missing text", "; no similar line found"),
            ("a\nb\n", " \n\t", "; no similar line found"),
            ("abc\n", "abd", "; no similar line found"),
            (
                "x\nopen the page\ny\n",
                long_old.as_str(),
                "; no similar text for the whole old_string, only its first line is near line 2 \"open the page\"",
            ),
        ];
        for (text, old, expected) in cases {
            assert_eq!(hint(text, old, "zzz"), expected);
        }
        // 줄바꿈 없는 파일 끝
        let shown = hint("one\ntwo hundred", "two hundrad\n", "zzz\n");
        assert!(
            shown.contains("start_line:2 end_line:2 expected_lines:2 with new_string"),
            "{shown}"
        );
    }
    #[test]
    fn large_file_is_searched_around_intact_pieces() {
        let target = "출력 경로를 확인하고 결과 파일을 저장한 뒤 종료한다";
        let mut text = "plain filler line\n".repeat(80_000);
        text.push_str(target);
        assert!(text.len() > SEED_FILE_BYTES);
        let old = target.replace("확인", "확언").replace("종료", "종료료");
        let windows = find_seed_windows(&text, &old);
        assert_eq!(windows.len(), 1);
        assert!(windows[0].start > text.len() - 200 && windows[0].end == text.len());
        let shown = hint(&text, &old, "zzz");
        assert!(
            shown.starts_with("; closest text is line 80001, 2 characters differ; "),
            "{shown}"
        );

        // 떨어진 두 곳
        text.insert_str(0, &format!("{target}\n"));
        let shown = hint(&text, &old, "zzz");
        assert!(
            shown.starts_with(
                "; ambiguous: 2 places are equally near, 2 characters differ: line 1 "
            ),
            "{shown}"
        );
        // 흔한 조각은 전체 검색
        assert!(find_seed_windows(&text, "plain filler line\nplain fillex line").is_empty());
    }
    #[test]
    fn expired_time_limit_is_reported() {
        let text = "filler line\n".repeat(5_000);
        let shown = describe_missing_old(&text, "구하는 문장", "zzz", Duration::ZERO);
        assert_eq!(
            shown,
            "; no similar text found (search stopped at its 0 ms limit, line 683 of 5000)"
        );
        // 검색 시간 소진 뒤에도 차이는 정확
        let shown = describe_missing_old("bravo charlie\n", "bravo charlix", "zzz", Duration::ZERO);
        assert!(
            shown.contains("1 character differs; line 1 has \"charlie\""),
            "{shown}"
        );
    }
    #[test]
    fn scan_distance_equals_full_table_distance() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut draw = |bound: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % bound as u64) as usize
        };
        let letters = ['a', 'b', '가', '각', '😀'];
        for round in 0..400 {
            let text: Vec<char> = (0..300).map(|_| letters[draw(5)]).collect();
            let length = 1 + draw(200);
            let start = draw(300 - length);
            let mut pattern = text[start..start + length].to_vec();
            for _ in 0..draw(1 + length / 3) {
                let row = draw(pattern.len());
                match draw(3) {
                    0 => pattern[row] = letters[draw(5)],
                    1 => pattern.insert(row, letters[draw(5)]),
                    _ if pattern.len() > 1 => drop(pattern.remove(row)),
                    _ => {}
                }
            }
            for anchored in [false, true] {
                // 전체 표 계산
                let mut column: Vec<usize> = (0..=pattern.len()).collect();
                let mut best = usize::MAX;
                for (index, ch) in text.iter().enumerate() {
                    let mut diagonal = column[0];
                    column[0] = if anchored { index + 1 } else { 0 };
                    for row in 1..=pattern.len() {
                        let step = diagonal + usize::from(pattern[row - 1] != *ch);
                        diagonal = column[row];
                        column[row] = step.min(diagonal + 1).min(column[row - 1] + 1);
                    }
                    best = best.min(column[pattern.len()]);
                }
                let limit = draw(pattern.len() + 1);
                let deadline = Instant::now() + Duration::from_secs(10);
                let chars = text.iter().copied().enumerate();
                let scan = scan_chars(chars, &pattern, limit, anchored, deadline);
                let expected = if best <= limit { best } else { usize::MAX };
                assert_eq!(scan.distance, expected, "round {round} anchored {anchored}");
            }
        }
    }
}

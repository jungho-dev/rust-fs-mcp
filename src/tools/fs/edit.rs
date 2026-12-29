//! edit.rs
//! tools::fs::edit
//!
//! replace-text-block (exact block replace) and edit-lines-by-number (1-based line range replace) handlers.
//! Both keep the file's legacy encoding, BOM, and dominant EOL style, and commit once per file and call.
//! dryRun:true runs every validation and the encode, then returns the unified diff instead of writing.
//!

use super::edit_hint::{HINT_TIME_LIMIT, describe_missing_old};
use super::shared::{
    FileState, LOCK_WAIT, Target, adapt_eol, detect_dominant_eol, edit_lines_touched, edit_touched,
    lf_to_crlf, lock_targets, window_line_count,
};
use super::write::commit_file;
use crate::core::batch::{BatchItem, create_batch_response, run_batch, run_batch_mutation};
use crate::core::config::{canonical_key, ensure_path_allowed};
use crate::core::diff::{DiffSpec, DiffSummary, render_unified_diff};
use crate::core::response::RawResult;
use crate::tools::args::common::{bool_field, item_content};
use serde_json::{Value, json};
use std::path::PathBuf;

#[derive(Clone, Copy)]
enum EditKind {
    Block,
    Lines,
}

// 1. Edit tools ---------------------------------------------------------------
pub fn handle_replace_text_block(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    // diff 줄바꿈 보존 (dryRun 한정)
    let full = items.iter().any(|item| bool_field(item, "dryRun", false));
    create_batch_response(
        "replace-text-block",
        run_edits(items, EditKind::Block),
        full,
    )
}
pub fn handle_edit_lines_by_number(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let full = items.iter().any(|item| bool_field(item, "dryRun", false));
    create_batch_response(
        "edit-lines-by-number",
        run_edits(items, EditKind::Lines),
        full,
    )
}
pub(super) fn edit_item(item: &Value) -> RawResult {
    edit_group(&[item], EditKind::Block)
        .pop()
        .unwrap_or_else(|| RawResult::error("replace-text-block lost an item result"))
}
fn edit_lines_item(item: &Value) -> RawResult {
    edit_group(&[item], EditKind::Lines)
        .pop()
        .unwrap_or_else(|| RawResult::error("edit-lines-by-number lost an item result"))
}
// 한 호출에서 같은 파일을 여러 번 고치면 판독과 기록을 한 번으로 묶는다
fn run_edits(items: &[Value], kind: EditKind) -> Vec<BatchItem> {
    // 1. 파일별 항목 묶음 (요청 순서 유지)
    let mut groups: Vec<(Option<PathBuf>, Vec<usize>)> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let path = item
            .get("file_path")
            .and_then(Value::as_str)
            .and_then(|path| ensure_path_allowed(path).ok());
        let known = groups
            .iter_mut()
            .find(|(grouped, _)| path.is_some() && *grouped == path);
        match known {
            Some((_, members)) => members.push(index),
            None => groups.push((path, vec![index])),
        }
    }

    // 2. 묶을 항목이 없거나, 본문 파일이 편집 대상이거나, 한 파일을 여러 표기로 부르면 항목별 순서대로
    let payloads: Vec<String> = items
        .iter()
        .flat_map(|item| {
            ["old_string_path", "new_string_path", "replacement_path"]
                .into_iter()
                .filter_map(|key| item.get(key).and_then(Value::as_str))
                .map(canonical_key)
        })
        .collect();
    let has_groups = groups.len() < items.len();
    let targets: Vec<String> = groups
        .iter()
        .filter(|_| has_groups && (groups.len() > 1 || !payloads.is_empty()))
        .filter_map(|(path, _)| path.as_deref())
        .map(|path| canonical_key(&path.to_string_lossy()))
        .collect();
    let feeds_target = targets.iter().any(|target| payloads.contains(target));
    // 대소문자나 링크만 다른 같은 파일은 묶으면 요청 순서가 뒤바뀐다
    let is_aliased = (1..targets.len()).any(|index| targets[..index].contains(&targets[index]));
    if !has_groups || feeds_target || is_aliased {
        return match kind {
            EditKind::Block => run_batch_mutation(items, edit_touched, edit_item),
            EditKind::Lines => run_batch_mutation(items, edit_lines_touched, edit_lines_item),
        };
    }

    // 3. 묶음별 편집 결과를 요청 순서로 되돌림
    let mut results: Vec<Option<RawResult>> = items.iter().map(|_| None).collect();
    for (_, members) in groups {
        let grouped: Vec<&Value> = members.iter().map(|index| &items[*index]).collect();
        for (index, result) in members.into_iter().zip(edit_group(&grouped, kind)) {
            results[index] = Some(result);
        }
    }
    let mut results = results.into_iter().flatten();
    run_batch(items, |_| {
        results
            .next()
            .unwrap_or_else(|| RawResult::error("batch edit lost an item result"))
    })
}
// 같은 파일을 가리키는 항목들: 잠금, 판독, 메모리 편집, 기록 1회
fn edit_group(items: &[&Value], kind: EditKind) -> Vec<RawResult> {
    let fail_all = |message: String| -> Vec<RawResult> {
        items
            .iter()
            .map(|_| RawResult::error(message.clone()))
            .collect()
    };

    // 1. 대상 잠금과 판독
    let Some(path) = items
        .first()
        .and_then(|item| item.get("file_path"))
        .and_then(Value::as_str)
    else {
        return fail_all("file_path must be a string".to_string());
    };
    let target = match ensure_path_allowed(path) {
        Ok(path) => Target::resolve(path),
        Err(error) => return fail_all(error),
    };
    let writes = items.iter().any(|item| !bool_field(item, "dryRun", false));
    let _guard = if writes {
        match lock_targets(&[&target], LOCK_WAIT) {
            Ok(guard) => Some(guard),
            Err(error) => return fail_all(error),
        }
    } else {
        None
    };
    let mut state = match FileState::load(target, None) {
        Ok(state) => state,
        Err(error) => return fail_all(error),
    };

    // 2. 항목별 메모리 편집 (실패 항목은 본문을 바꾸지 않는다)
    let results: Vec<Result<RawResult, String>> = items
        .iter()
        .map(|item| match kind {
            EditKind::Block => apply_block(item, &mut state),
            EditKind::Lines => apply_lines(item, &mut state),
        })
        .collect();

    // 3. 기록 1회
    let committed = if state.changed {
        state.encode().and_then(|bytes| {
            commit_file(&state.real, &bytes, Some(&state.stamp))
                .map_err(|error| format!("Failed to write {}: {error}", state.display))
        })
    } else {
        Ok(())
    };
    items
        .iter()
        .zip(results)
        .map(|(item, result)| match (result, &committed) {
            (Err(error), _) => RawResult::error(error),
            (Ok(_), Err(error)) if !bool_field(item, "dryRun", false) => {
                RawResult::error(error.clone())
            }
            (Ok(result), _) => result,
        })
        .collect()
}
fn apply_block(item: &Value, state: &mut FileState) -> Result<RawResult, String> {
    let old_string = item_content(item, "old_string", "old_string_path")?;
    let new_string = item_content(item, "new_string", "new_string_path")?;
    let dry_run = bool_field(item, "dryRun", false);
    // 빈 old_string은 모든 문자 경계에 삽입되어 파일 전체를 손상시키므로 거부.
    if old_string.is_empty() {
        return Err("old_string must not be empty".to_string());
    }

    // 1. BOM 을 직접 가리키는 편집은 BOM 을 본문에 둔 채 비교
    let names_bom = state.bom_char && old_string.starts_with('\u{FEFF}');
    if names_bom {
        state.join_bom();
    }
    let outcome = replace_block(item, state, &old_string, &new_string);
    if names_bom {
        state.split_bom();
    }
    let (count, eol_mode, before) = outcome?;

    // 2. 응답
    let mut structured = json!({
        "file_path": state.display,
        "replacements": count,
        "bytes": state.encoded_len,
        "eolMode": eol_mode
    });
    if let Some(label) = state.legacy_label() {
        structured["encoding"] = json!(label);
    }
    let Some(before) = before.filter(|_| dry_run) else {
        return Ok(RawResult::structured(
            format!("Edited {} ({count} replacements)", state.display),
            structured,
        ));
    };
    let headline = format!("Would edit {} ({count} replacements)", state.display);
    let preview = preview_result(&before.current, &state.current, headline, structured);
    before.restore(state);
    Ok(preview)
}
// dryRun 항목이 되돌릴 본문
struct Snapshot {
    current: String,
    encoded_len: usize,
    bom_char: bool,
    changed: bool,
}
impl Snapshot {
    fn take(state: &FileState) -> Self {
        Self {
            current: state.current.clone(),
            encoded_len: state.encoded_len,
            bom_char: state.bom_char,
            changed: state.changed,
        }
    }
    fn restore(self, state: &mut FileState) {
        state.current = self.current;
        state.encoded_len = self.encoded_len;
        state.bom_char = self.bom_char;
        state.changed = self.changed;
        state.split_bom();
    }
}
type BlockOutcome = (usize, &'static str, Option<Snapshot>);
fn replace_block(
    item: &Value,
    state: &mut FileState,
    old_string: &str,
    new_string: &str,
) -> Result<BlockOutcome, String> {
    let text = state.current.as_str();
    let (old, new, mut eol_mode) = resolve_edit_strings(text, old_string, new_string);

    // 1. 매치 구간 (LF 로 시작하는 old_string 이 CRLF 를 가르지 않게 CR 포함)
    let crlf_new = if old.starts_with('\n') {
        lf_to_crlf(&new)
    } else {
        String::new()
    };
    let mut edits: Vec<(usize, usize, &str)> = Vec::new();
    let mut match_lines = Vec::new();
    let mut line_number = 1usize;
    let mut cursor = 0usize;
    while let Some(offset) = text[cursor..].find(&old) {
        let start = cursor + offset;
        let end = start + old.len();
        line_number += memchr::memchr_iter(b'\n', &text.as_bytes()[cursor..start]).count();
        match_lines.push(line_number);
        line_number += memchr::memchr_iter(b'\n', old.as_bytes()).count();
        if old.starts_with('\n') && start > cursor && text.as_bytes()[start - 1] == b'\r' {
            edits.push((start - 1, end, &crlf_new));
            eol_mode = "lf_to_crlf";
        } else {
            edits.push((start, end, &new));
        }
        cursor = end;
    }

    // 2. 매치 수 검증
    let count = edits.len();
    if count == 0 {
        return Err(format!(
            "old_string was not found{}",
            describe_missing_old(text, &old, &new, HINT_TIME_LIMIT)
        ));
    }
    // 미지정 다중 매치 거부 (스키마 기본값 1, replace_all은 전부, expected_replacements 우선)
    let expected = match item.get("expected_replacements").and_then(Value::as_u64) {
        Some(value) => value as usize,
        None if bool_field(item, "replace_all", false) => count,
        None => 1,
    };
    if count != expected {
        let listed: Vec<String> = match_lines.iter().take(10).map(usize::to_string).collect();
        return Err(format!(
            "Expected {expected} replacement(s) but found {count} (lines {}{}); add surrounding context to old_string or set expected_replacements:{count}",
            listed.join(", "),
            if count > 10 { ", ..." } else { "" }
        ));
    }

    // 3. 본문 반영
    let before = bool_field(item, "dryRun", false).then(|| Snapshot::take(state));
    state.splice(&edits)?;
    Ok((count, eol_mode, before))
}
fn apply_lines(item: &Value, state: &mut FileState) -> Result<RawResult, String> {
    let Some(start_line) = item.get("start_line").and_then(Value::as_u64) else {
        return Err("start_line must be a positive integer".to_string());
    };
    if start_line == 0 {
        return Err("start_line is 1-based and must be >= 1".to_string());
    }
    let end_line = item
        .get("end_line")
        .and_then(Value::as_u64)
        .unwrap_or(start_line);
    if end_line < start_line {
        return Err("end_line must be >= start_line".to_string());
    }
    let after = bool_field(item, "after", false);
    let mut replacement = match item.get("replacement").and_then(Value::as_str) {
        Some(value) => value.to_string(),
        None => item_content(item, "replacement", "replacement_path")?,
    };
    // 첫 줄을 BOM 까지 그대로 옮겨 온 교체문
    if state.bom_char && start_line == 1 && !after && replacement.starts_with('\u{FEFF}') {
        replacement.drain(..'\u{FEFF}'.len_utf8());
    }
    let text = state.current.as_str();

    let eol = detect_dominant_eol(text.as_bytes());
    let total_lines = window_line_count(text);

    // expected_lines는 파일 전체 줄 수 드리프트 가드. 실사용 오류 전수가 "교체 범위 길이"로
    // 값을 준 경우라 범위 길이(end_line-start_line+1) 일치도 통과시킨다.
    if let Some(expected) = item.get("expected_lines").and_then(Value::as_u64)
        && total_lines as u64 != expected
        && end_line - start_line + 1 != expected
    {
        return Err(format!(
            "Expected {expected} lines but file has {total_lines} (expected_lines is the whole-file line count; the selected range {start_line}-{end_line} spans {} lines)",
            end_line - start_line + 1
        ));
    }
    // 빈 파일은 after 로 1번 줄 뒤 삽입만 허용
    let fills_empty = after && total_lines == 0 && start_line == 1;
    if start_line as usize > total_lines && !fills_empty {
        return Err(format!(
            "start_line {start_line} exceeds file line count {total_lines}"
        ));
    }
    let effective_end = (end_line as usize).min(total_lines.max(1));
    let (start_range, end_range) = if total_lines == 0 {
        ((0, 0), (0, 0))
    } else {
        line_range_pair(text, start_line as usize - 1, effective_end - 1)
    };

    let mut insert = replacement.replace("\r\n", "\n");
    if eol == "\r\n" {
        insert = lf_to_crlf(&insert);
    }
    // 끝 개행 없는 마지막 줄: 교체, 삽입 뒤에도 끝 개행 없음 (빈 마지막 줄은 개행이 곧 내용)
    let is_unterminated = end_range.1 > 0 && !text[..end_range.1].ends_with('\n');
    if is_unterminated {
        let last_line = insert.strip_suffix(eol).unwrap_or(&insert);
        if !last_line.is_empty() && !last_line.ends_with('\n') {
            insert.truncate(last_line.len());
        }
        if after && !insert.is_empty() {
            insert.insert_str(0, eol);
        }
    } else if !insert.is_empty() && !insert.ends_with(['\n', '\r']) {
        insert.push_str(eol);
    }
    let action = if after {
        "insert_after"
    } else if insert.is_empty() {
        "delete"
    } else {
        "replace"
    };
    let lines_changed = if after {
        0
    } else {
        effective_end - start_line as usize + 1
    };
    let start = if after { end_range.1 } else { start_range.0 };
    let before = bool_field(item, "dryRun", false).then(|| Snapshot::take(state));
    state.splice(&[(start, end_range.1, &insert)])?;

    let mut structured = json!({
        "file_path": state.display,
        "action": action,
        "start_line": start_line,
        "end_line": effective_end,
        "lines_removed": lines_changed,
        // 후속 라인 편집이 갱신된 줄 수를 기준 삼도록 편집 후 전체 줄 수를 반환한다.
        "total_lines": window_line_count(&state.current),
        "bytes": state.encoded_len,
        "eol": match eol { "\r\n" => "crlf", _ => "lf" }
    });
    if let Some(label) = state.legacy_label() {
        structured["encoding"] = json!(label);
    }
    let range = format!("{} (lines {start_line}-{effective_end})", state.display);
    let Some(before) = before else {
        return Ok(RawResult::structured(
            format!("{action} {range}"),
            structured,
        ));
    };
    let headline = format!("Would {action} {range}");
    let preview = preview_result(&before.current, &state.current, headline, structured);
    before.restore(state);
    Ok(preview)
}
// 2. Dry-run preview ----------------------------------------------------------
// bytes: 쓰기 예정 인코딩 크기
fn preview_result(old: &str, new: &str, headline: String, mut structured: Value) -> RawResult {
    let label = structured["file_path"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    // CRLF 접힘 diff 대신 바이트 비교
    let unchanged = old == new;
    let summary = if unchanged {
        DiffSummary::default()
    } else {
        render_unified_diff(old, new, &label, &label, &DiffSpec::default())
    };
    structured["dryRun"] = json!(true);
    structured["identical"] = json!(unchanged);
    structured["insertions"] = json!(summary.insertions);
    structured["deletions"] = json!(summary.deletions);
    structured["hunks"] = json!(summary.hunks);
    let eol_only = !unchanged && summary.identical;
    if summary.eol_changed || eol_only {
        structured["eolChanged"] = json!(true);
    }

    let mut text = headline;
    text.push('\n');
    if unchanged {
        text.push_str("No changes: the edit leaves the file identical");
    } else if eol_only {
        text.push_str("Only line endings would change; the diff folds CRLF to LF");
    } else {
        text.push_str(summary.unified.trim_end_matches('\n'));
    }
    RawResult::structured(text, structured)
}
// 3. EOL and line range helpers -----------------------------------------------
// start_idx/end_idx(0-based, start_idx <= end_idx, 둘 다 total_lines 범위 내로 clamp된 값)
// 두 줄의 byte range만 찾는다. end_idx 줄에 닿으면 즉시 반환해 그 이후는 스캔하지 않는다.
fn line_range_pair(
    text: &str,
    start_idx: usize,
    end_idx: usize,
) -> ((usize, usize), (usize, usize)) {
    let bytes = text.as_bytes();
    let mut line_start = 0usize;
    let mut current = 0usize;
    let mut start_range = (0usize, 0usize);
    let mut end_range = (0usize, 0usize);
    for index in memchr::memchr_iter(b'\n', bytes) {
        let range = (line_start, index + 1);
        if current == start_idx {
            start_range = range;
        }
        if current == end_idx {
            return (start_range, range);
        }
        line_start = index + 1;
        current += 1;
    }
    if line_start < bytes.len() {
        let range = (line_start, bytes.len());
        if current == start_idx {
            start_range = range;
        }
        if current == end_idx {
            end_range = range;
        }
    }
    (start_range, end_range)
}
fn resolve_edit_strings(text: &str, old: &str, new: &str) -> (String, String, &'static str) {
    if text.contains(old) {
        // 한 줄 앵커의 여러 줄 교체문은 파일 우세 EOL 적용
        if old.contains('\n') {
            return (old.to_string(), new.to_string(), "raw");
        }
        let (new, mode) = adapt_eol(text.as_bytes(), new.to_string());
        return (old.to_string(), new, mode);
    }
    let file_has_crlf = text.contains("\r\n");
    let old_has_crlf = old.contains("\r\n");
    if file_has_crlf && !old_has_crlf {
        let new_old = lf_to_crlf(old);
        if text.contains(&new_old) {
            return (new_old, lf_to_crlf(new), "lf_to_crlf");
        }
    }
    if !file_has_crlf && old_has_crlf {
        let new_old = old.replace("\r\n", "\n");
        if text.contains(&new_old) {
            return (new_old, new.replace("\r\n", "\n"), "crlf_to_lf");
        }
    }
    (old.to_string(), new.to_string(), "raw")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::plant_missing_paths;
    use crate::tools::fs::make_temp_dir;
    use std::time::{Duration, Instant};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn missing_target_names_the_likely_place() {
        let dir = make_temp_dir("rust-fs-mcp-edit-missing");
        for (missing, hint) in plant_missing_paths(&dir) {
            let path = missing.display().to_string();
            let start = format!(
                "Error: Path does not exist: {path}; nearest existing folder: {}",
                dir.display()
            );
            let block = json!({ "file_path": path, "old_string": "x", "new_string": "y" });
            let lines = json!({ "file_path": path, "start_line": 1, "replacement": "y" });
            for result in [edit_item(&block), edit_lines_item(&lines)] {
                let text = result.content[0]["text"].as_str().unwrap();
                assert!(result.is_error, "{text}");
                assert!(text.starts_with(&start) && text.contains(&hint), "{text}");
            }
            assert!(!missing.exists());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_replaces_single_line_crlf_preserved() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-replace");

        let path = dir.join("sample.txt");
        let initial = (1..=20)
            .map(|index| format!("line {index}\r\n"))
            .collect::<String>();
        std::fs::write(&path, initial).unwrap();

        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 15,
            "end_line": 15,
            "replacement": "line 15 REPLACED"
        }));
        assert!(!result.is_error, "{result:?}");
        let edited = std::fs::read_to_string(&path).unwrap();
        assert!(edited.contains("line 14\r\nline 15 REPLACED\r\nline 16\r\n"));
        assert!(!edited.contains("line 15\r\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_deletes_range() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-delete");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();

        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 3,
            "end_line": 4,
            "replacement": ""
        }));
        assert!(!result.is_error, "{result:?}");
        let edited = std::fs::read_to_string(&path).unwrap();
        assert_eq!(edited, "a\nb\ne\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_inserts_after_line() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-insert");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\nb\nc\n").unwrap();

        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 2,
            "end_line": 2,
            "replacement": "INSERTED",
            "after": true
        }));
        assert!(!result.is_error, "{result:?}");
        let edited = std::fs::read_to_string(&path).unwrap();
        assert_eq!(edited, "a\nb\nINSERTED\nc\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_rejects_out_of_range() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-oor");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\nb\n").unwrap();
        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 99,
            "replacement": "X"
        }));
        assert!(result.is_error, "{result:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_rejects_empty_old_string() {
        let dir = make_temp_dir("rust-fs-mcp-edit-empty-old");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "ab").unwrap();
        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "",
            "new_string": "x"
        }));
        assert!(result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ab");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_accepts_range_length_expected_lines() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-rangelen");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 2,
            "end_line": 4,
            "expected_lines": 3,
            "replacement": "X"
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nX\ne\n");
        // 전체 줄 수도, 범위 길이도 아니면 여전히 오류.
        let bad = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 1,
            "end_line": 1,
            "expected_lines": 99,
            "replacement": "Y"
        }));
        assert!(bad.is_error, "{bad:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_counts_multiple_replacements_single_pass() {
        let dir = make_temp_dir("rust-fs-mcp-edit-multi");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "aa bb aa cc aa").unwrap();
        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "aa",
            "new_string": "ZZ",
            "expected_replacements": 3
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ZZ bb ZZ cc ZZ");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn not_found_reports_first_applicable_hint() {
        let dir = make_temp_dir("rust-fs-mcp-edit-not-found-hint");
        let path = dir.join("sample.rs");
        std::fs::write(
            &path,
            "fn a() {\n    let x = 1;\n    let y = 2;\n}\nbravo charlie\n",
        )
        .unwrap();
        let display = path.display().to_string();
        let cases = [
            (
                "let x = 9;",
                "let y = 2;",
                "; new_string is already present at line 3",
            ),
            (
                "  let x = 1;\n  let y = 2;",
                "let z = 3;",
                "; lines 2-3 match except for whitespace",
            ),
            (
                "let  x =  1;",
                "let z = 3;",
                "; lines 2-2 match except for whitespace",
            ),
            (
                "bravo charlix",
                "zzz",
                "; closest text is line 5, 1 character differs; ",
            ),
            ("qqqqqqqq", "zzz", "; no similar line found"),
        ];
        for (old, new, hint) in cases {
            let result = edit_item(&json!({
                "file_path": display, "old_string": old, "new_string": new
            }));
            assert!(result.is_error, "{result:?}");
            let text = result.content[0]["text"].as_str().unwrap();
            let expected = format!("Error: old_string was not found{hint}");
            assert!(text.starts_with(&expected), "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn replace_all_replaces_every_match_unless_expected_is_given() {
        let dir = make_temp_dir("rust-fs-mcp-edit-replace-all");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "aa bb aa cc aa").unwrap();
        let display = path.display().to_string();
        let mismatch = edit_item(&json!({
            "file_path": display, "old_string": "aa", "new_string": "ZZ",
            "replace_all": true, "expected_replacements": 2
        }));
        assert!(mismatch.is_error, "{mismatch:?}");
        let text = mismatch.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains("Expected 2 replacement(s) but found 3"),
            "{text}"
        );
        let result = edit_item(&json!({
            "file_path": display, "old_string": "aa", "new_string": "ZZ", "replace_all": true
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.structured.unwrap()["replacements"], 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ZZ bb ZZ cc ZZ");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_without_expected_replacements_rejects_multiple_matches() {
        // 미지정 다중 매치 거부
        let dir = make_temp_dir("rust-fs-mcp-edit-default-one");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "foo\nkeep\nfoo\n").unwrap();
        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "foo",
            "new_string": "bar"
        }));
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap();
        assert!(text.contains("found 2 (lines 1, 3)"), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "foo\nkeep\nfoo\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_preserves_missing_trailing_newline() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-notrail");

        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\nb").unwrap();
        let result = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 2,
            "end_line": 2,
            "replacement": "B"
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nB");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_never_adds_a_missing_final_newline() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-final-eol");
        let path = dir.join("sample.txt");
        let display = path.display().to_string();
        for (before, start, after, replacement, expected) in [
            ("a\nb", 2, false, "c\n", "a\nc"),
            ("a\r\nb", 2, false, "c\n", "a\r\nc"),
            ("a\nb", 2, false, "c\r\n", "a\nc"),
            ("a\nb", 2, false, "c\nd\n", "a\nc\nd"),
            ("a", 1, false, "c\n", "c"),
            ("a\nb", 2, true, "c\n", "a\nb\nc"),
            ("a\r\nb", 2, true, "c", "a\r\nb\r\nc"),
            // 빈 마지막 줄 = 개행이 내용
            ("a\nb", 2, false, "\n", "a\n\n"),
            ("a\nb", 2, false, "c\n\n", "a\nc\n\n"),
            ("a\nb", 2, true, "\n", "a\nb\n\n"),
            // 끝 개행이 있는 줄은 그대로
            ("a\nb", 1, false, "c", "c\nb"),
            ("a\nb", 1, true, "c", "a\nc\nb"),
            ("a\nb\n", 2, false, "c", "a\nc\n"),
            ("a\nb", 2, false, "", "a\n"),
        ] {
            std::fs::write(&path, before).unwrap();
            let edited = edit_lines_item(&json!({
                "file_path": display, "start_line": start, "replacement": replacement, "after": after
            }));
            assert!(!edited.is_error, "{edited:?}");
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                expected,
                "{before:?} {start} {after} {replacement:?}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_replacement_path_honors_offset_length() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-replpath");

        let target = dir.join("sample.txt");
        std::fs::write(&target, "a\nb\nc\n").unwrap();
        let source = dir.join("repl.txt");
        std::fs::write(&source, "XXXBYYY").unwrap();
        let result = edit_lines_item(&json!({
            "file_path": target.display().to_string(),
            "start_line": 2,
            "end_line": 2,
            "replacement_path": source.display().to_string(),
            "replacement_offset": 3,
            "replacement_length": 1
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a\nB\nc\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn edit_lines_replacement_path_no_length_not_duplicated() {
        let dir = make_temp_dir("rust-fs-mcp-edit-lines-nodup");

        let target = dir.join("sample.txt");
        std::fs::write(&target, "a\nb\nc\n").unwrap();
        let source = dir.join("repl.txt");
        std::fs::write(&source, "HELLO").unwrap();
        let result = edit_lines_item(&json!({
            "file_path": target.display().to_string(),
            "start_line": 2,
            "end_line": 2,
            "replacement_path": source.display().to_string()
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "a\nHELLO\nc\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn applied_edit_responses_match_pre_dry_run_snapshot() {
        // dryRun 도입 전 응답 스냅샷
        let dir = make_temp_dir("rust-fs-mcp-edit-snapshot");
        let path = dir.join("sample.txt");
        let display = path.display().to_string();
        std::fs::write(&path, "one\ntwo\nthree\n").unwrap();

        let edited = edit_item(&json!({
            "file_path": display,
            "old_string": "two",
            "new_string": "TWO"
        }));
        assert_eq!(
            edited.content[0]["text"],
            format!("Edited {display} (1 replacements)")
        );
        assert_eq!(
            edited.structured,
            Some(json!({"file_path": display, "replacements": 1, "bytes": 14, "eolMode": "raw"}))
        );
        let lines = edit_lines_item(&json!({
            "file_path": display,
            "start_line": 3,
            "replacement": "THREE"
        }));
        assert_eq!(
            lines.content[0]["text"],
            format!("replace {display} (lines 3-3)")
        );
        assert_eq!(
            lines.structured,
            Some(json!({
                "file_path": display,
                "action": "replace",
                "start_line": 3,
                "end_line": 3,
                "lines_removed": 1,
                "total_lines": 3,
                "bytes": 14,
                "eol": "lf"
            }))
        );
        let batch = handle_replace_text_block(&json!({"items": [{
            "file_path": display,
            "old_string": "one",
            "new_string": "ONE"
        }]}));
        assert_eq!(
            batch.content[0]["text"],
            format!("replace-text-block: 1/1 succeeded\n\n- [1] OK {display}")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "ONE\nTWO\nTHREE\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dry_run_keeps_crlf_bytes_and_diffs_only_changed_lines() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dry-crlf");
        let path = dir.join("sample.txt");
        let initial = (1..=20)
            .map(|index| format!("line {index}\r\n"))
            .collect::<String>();
        std::fs::write(&path, &initial).unwrap();

        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "line 10\n",
            "new_string": "LINE 10\n",
            "dryRun": true
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), initial.as_bytes());
        let text = result.content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Would edit "), "{text}");
        assert!(text.contains("\n-line 10\n+LINE 10\n"), "{text}");
        assert!(text.contains("@@ -7,7 +7,7 @@"), "{text}");
        assert!(
            !text.contains('\r') && !text.contains(" line 1\n"),
            "{text}"
        );
        let structured = result.structured.unwrap();
        assert_eq!(structured["dryRun"], true);
        assert_eq!(structured["identical"], false);
        assert_eq!(structured["eolMode"], "lf_to_crlf");
        assert_eq!(
            (
                &structured["insertions"],
                &structured["deletions"],
                &structured["hunks"]
            ),
            (&json!(1), &json!(1), &json!(1))
        );
        assert_eq!(structured["bytes"], initial.len());
        assert!(structured.get("eolChanged").is_none());

        let lines = edit_lines_item(&json!({
            "file_path": path.display().to_string(),
            "start_line": 20,
            "replacement": "last",
            "dryRun": true
        }));
        assert!(!lines.is_error, "{lines:?}");
        assert_eq!(std::fs::read(&path).unwrap(), initial.as_bytes());
        let text = lines.content[0]["text"].as_str().unwrap();
        assert!(text.starts_with("Would replace "), "{text}");
        assert!(text.ends_with("-line 20\n+last"), "{text}");
        assert_eq!(lines.structured.unwrap()["total_lines"], 20);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dry_run_keeps_euc_kr_bytes() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dry-euckr");
        let path = dir.join("legacy.txt");
        let (bytes, _, _) = encoding_rs::EUC_KR.encode("한글 line1\nline2 한글\n");
        std::fs::write(&path, &bytes).unwrap();

        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "line2 한글",
            "new_string": "둘째 줄",
            "dryRun": true
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), bytes.as_ref());
        let text = result.content[0]["text"].as_str().unwrap();
        assert!(text.contains("-line2 한글\n+둘째 줄"), "{text}");
        let structured = result.structured.unwrap();
        assert_eq!(structured["encoding"], "EUC-KR");
        let (expected, _, _) = encoding_rs::EUC_KR.encode("한글 line1\n둘째 줄\n");
        assert_eq!(structured["bytes"], expected.len());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dry_run_still_reports_validation_errors() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dry-errors");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "foo\nkeep\nfoo\n").unwrap();
        let display = path.display().to_string();

        let ambiguous = edit_item(&json!({
            "file_path": display, "old_string": "foo", "new_string": "bar", "dryRun": true
        }));
        assert!(ambiguous.is_error, "{ambiguous:?}");
        let text = ambiguous.content[0]["text"].as_str().unwrap();
        assert!(text.contains("found 2 (lines 1, 3)"), "{text}");
        let missing = edit_item(&json!({
            "file_path": display, "old_string": "nope", "new_string": "x", "dryRun": true
        }));
        assert!(missing.is_error, "{missing:?}");
        let drift = edit_lines_item(&json!({
            "file_path": display, "start_line": 1, "expected_lines": 9,
            "replacement": "x", "dryRun": true
        }));
        assert!(drift.is_error, "{drift:?}");
        let range = edit_lines_item(&json!({
            "file_path": display, "start_line": 99, "replacement": "x", "dryRun": true
        }));
        assert!(range.is_error, "{range:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "foo\nkeep\nfoo\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn single_line_anchor_keeps_the_file_eol_in_multi_line_text() {
        let dir = make_temp_dir("rust-fs-mcp-edit-anchor-eol");
        let crlf_path = dir.join("crlf.txt");
        std::fs::write(&crlf_path, "a\r\nb\r\nc\r\n").unwrap();
        let crlf_edit = edit_item(&json!({
            "file_path": crlf_path.display().to_string(),
            "old_string": "b",
            "new_string": "x\ny"
        }));
        assert!(!crlf_edit.is_error, "{crlf_edit:?}");
        assert_eq!(
            std::fs::read_to_string(&crlf_path).unwrap(),
            "a\r\nx\r\ny\r\nc\r\n"
        );
        assert_eq!(crlf_edit.structured.unwrap()["eolMode"], "lf_to_crlf");

        let lf_path = dir.join("lf.txt");
        std::fs::write(&lf_path, "a\nb\nc\n").unwrap();
        let lf_edit = edit_item(&json!({
            "file_path": lf_path.display().to_string(),
            "old_string": "b",
            "new_string": "x\r\ny"
        }));
        assert!(!lf_edit.is_error, "{lf_edit:?}");
        assert_eq!(std::fs::read_to_string(&lf_path).unwrap(), "a\nx\ny\nc\n");
        assert_eq!(lf_edit.structured.unwrap()["eolMode"], "crlf_to_lf");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dry_run_reports_identical_and_eol_only_results() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dry-same");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "a\r\nb\r\nc\r\n").unwrap();
        let display = path.display().to_string();

        let same = edit_item(&json!({
            "file_path": display, "old_string": "b", "new_string": "b", "dryRun": true
        }));
        let text = same.content[0]["text"].as_str().unwrap();
        assert!(
            text.ends_with("\nNo changes: the edit leaves the file identical"),
            "{text}"
        );
        assert_eq!(same.structured.unwrap()["identical"], true);
        let eol = edit_item(&json!({
            "file_path": display, "old_string": "b\r\n", "new_string": "b\n", "dryRun": true
        }));
        let text = eol.content[0]["text"].as_str().unwrap();
        assert!(
            text.ends_with("\nOnly line endings would change; the diff folds CRLF to LF"),
            "{text}"
        );
        let structured = eol.structured.unwrap();
        assert_eq!(
            (&structured["identical"], &structured["eolChanged"]),
            (&json!(false), &json!(true))
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\r\nb\r\nc\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dry_run_batch_keeps_diff_line_breaks() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dry-batch");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "one\ntwo\n").unwrap();

        let batch = handle_replace_text_block(&json!({"items": [{
            "file_path": path.display().to_string(),
            "old_string": "two",
            "new_string": "TWO",
            "dryRun": true
        }]}));
        let text = batch.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains("\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO"),
            "{text}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        let lines = handle_edit_lines_by_number(&json!({"items": [{
            "file_path": path.display().to_string(),
            "start_line": 1,
            "replacement": "ONE",
            "dryRun": true
        }]}));
        let text = lines.content[0]["text"].as_str().unwrap();
        assert!(text.contains("\n-one\n+ONE\n two"), "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn file_edit_matches_across_crlf_lf_mismatch() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-edit-eol-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.txt");
        std::fs::write(&path, "line 19\r\nline 20\r\nline 21\r\n").unwrap();

        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "line 20\n",
            "new_string": "",
            "expected_replacements": 1
        }));
        assert!(!result.is_error, "{result:?}");
        let edited = std::fs::read_to_string(&path).unwrap();
        assert_eq!(edited, "line 19\r\nline 21\r\n");

        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn concurrent_edit_item_keeps_every_update() {
        let dir = make_temp_dir("rust-fs-mcp-edit-concurrent");
        let path = dir.join("sample.txt");
        let initial = (0..8)
            .map(|index| format!("token-{index}-old\n"))
            .collect::<String>();
        std::fs::write(&path, initial).unwrap();
        let display = path.display().to_string();
        let start = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            for index in 0..8 {
                let display = &display;
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    let result = edit_item(&json!({
                        "file_path": display,
                        "old_string": format!("token-{index}-old"),
                        "new_string": format!("token-{index}-NEW")
                    }));
                    assert!(!result.is_error, "{result:?}");
                });
            }
        });
        let edited = std::fs::read_to_string(&path).unwrap();
        for index in 0..8 {
            assert!(edited.contains(&format!("token-{index}-NEW")), "{edited}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn leading_newline_match_keeps_crlf_pairs() {
        let dir = make_temp_dir("rust-fs-mcp-edit-leading-lf");
        let path = dir.join("a.txt");
        let display = path.display().to_string();
        for (before, old, new, after) in [
            (
                "a\r\nfoo\r\nb\r\n",
                "\nfoo",
                "\nnew\nfoo",
                "a\r\nnew\r\nfoo\r\nb\r\n",
            ),
            ("a\r\nfoo\r\nb", "\nfoo", "", "a\r\nb"),
            // 섞인 파일은 매치마다 제 줄 끝을 따른다
            (
                "a\r\nfoo\nb\nfoo\n",
                "\nfoo",
                "\nX\nY",
                "a\r\nX\r\nY\nb\nX\nY\n",
            ),
            ("a\r\n\r\nb\r\n", "\n", "\n\n", "a\r\n\r\n\r\n\r\nb\r\n\r\n"),
        ] {
            std::fs::write(&path, before).unwrap();
            let result = edit_item(&json!({
                "file_path": display, "old_string": old, "new_string": new, "replace_all": true
            }));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), after, "{old:?}");
            assert_eq!(result.structured.unwrap()["bytes"], after.len());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn utf8_bom_survives_first_line_and_named_edits() {
        let dir = make_temp_dir("rust-fs-mcp-edit-bom");
        let path = dir.join("a.ps1");
        let display = path.display().to_string();
        std::fs::write(&path, "\u{FEFF}one\r\ntwo\r\n").unwrap();
        for replacement in ["ONE", "\u{FEFF}1st"] {
            let result = edit_lines_item(&json!({
                "file_path": display, "start_line": 1, "replacement": replacement
            }));
            assert!(!result.is_error, "{result:?}");
            let expected = format!(
                "\u{FEFF}{}\r\ntwo\r\n",
                replacement.trim_start_matches('\u{FEFF}')
            );
            assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
            assert_eq!(result.structured.unwrap()["bytes"], expected.len());
        }
        // BOM 을 직접 가리키는 편집
        let kept = edit_item(&json!({
            "file_path": display, "old_string": "\u{FEFF}1st", "new_string": "\u{FEFF}2nd"
        }));
        assert!(!kept.is_error, "{kept:?}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "\u{FEFF}2nd\r\ntwo\r\n"
        );
        let removed = edit_item(&json!({
            "file_path": display, "old_string": "\u{FEFF}2nd", "new_string": "2nd"
        }));
        assert!(!removed.is_error, "{removed:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "2nd\r\ntwo\r\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn payload_file_bom_stays_out_of_the_text() {
        let dir = make_temp_dir("rust-fs-mcp-edit-payload-bom");
        let path = dir.join("a.txt");
        let payload = dir.join("payload.txt");
        std::fs::write(&path, "x=one\n").unwrap();
        std::fs::write(&payload, "\u{FEFF}새값").unwrap();
        let result = edit_item(&json!({
            "file_path": path.display().to_string(),
            "old_string": "one",
            "new_string_path": payload.display().to_string()
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x=새값\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn insert_after_rejects_lines_past_the_end() {
        let dir = make_temp_dir("rust-fs-mcp-edit-after-end");
        let path = dir.join("a.txt");
        let display = path.display().to_string();
        std::fs::write(&path, "a\nb").unwrap();
        let past = edit_lines_item(&json!({
            "file_path": display, "start_line": 99, "replacement": "c", "after": true
        }));
        assert!(past.is_error, "{past:?}");
        let text = past.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains("start_line 99 exceeds file line count 2"),
            "{text}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb");
        let last = edit_lines_item(&json!({
            "file_path": display, "start_line": 2, "replacement": "c", "after": true
        }));
        assert!(!last.is_error, "{last:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\nb\nc");
        std::fs::write(&path, "").unwrap();
        let empty = edit_lines_item(&json!({
            "file_path": display, "start_line": 1, "replacement": "c", "after": true
        }));
        assert!(!empty.is_error, "{empty:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "c\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn same_file_batch_applies_in_order_and_isolates_failures() {
        let dir = make_temp_dir("rust-fs-mcp-edit-same-file");
        let (euc, _, _) = encoding_rs::EUC_KR.encode("하나\n둘\n셋\n");
        let path = dir.join("euc.txt");
        let other = dir.join("other.txt");
        std::fs::write(&path, &euc).unwrap();
        std::fs::write(&other, "keep\n").unwrap();
        let display = path.display().to_string();
        let batch = handle_replace_text_block(&json!({"items": [
            { "file_path": display, "old_string": "하나", "new_string": "일" },
            { "file_path": display, "old_string": "둘", "new_string": "🙂" },
            { "file_path": other.display().to_string(), "old_string": "keep", "new_string": "kept" },
            { "file_path": display, "old_string": "셋", "new_string": "넷", "dryRun": true },
            { "file_path": display, "old_string": "일\n둘", "new_string": "12" }
        ]}));
        let text = batch.content[0]["text"].as_str().unwrap();
        assert!(text.contains("4/5 succeeded"), "{text}");
        assert!(text.contains("Failed to encode"), "{text}");
        let (expected, _, _) = encoding_rs::EUC_KR.encode("12\n셋\n");
        assert_eq!(std::fs::read(&path).unwrap(), expected.as_ref());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "kept\n");

        // 앞 항목이 고친 파일을 뒤 항목이 본문으로 읽는 배치
        let source = dir.join("source.txt");
        std::fs::write(&source, "old").unwrap();
        let chained = handle_replace_text_block(&json!({"items": [
            { "file_path": source.display().to_string(), "old_string": "old", "new_string": "mid" },
            { "file_path": source.display().to_string(), "old_string": "mid", "new_string": "new" },
            { "file_path": other.display().to_string(), "old_string": "kept",
              "new_string_path": source.display().to_string() }
        ]}));
        assert!(!chained.is_error, "{chained:?}");
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "new\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn aliased_folder_edits_keep_every_update() {
        let dir = make_temp_dir("rust-fs-mcp-edit-alias");
        let real = dir.join("real");
        let alias = dir.join("alias");
        std::fs::create_dir(&real).unwrap();
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&alias, &real])
            .output()
            .unwrap()
            .status
            .success();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&real, &alias).is_ok();
        assert!(linked);
        let initial: String = (0..300).map(|index| format!("k{index:03}=0\n")).collect();
        std::fs::write(real.join("a.txt"), initial).unwrap();
        let next = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for worker in 0..4 {
                let path = [&real, &alias][worker % 2]
                    .join("a.txt")
                    .display()
                    .to_string();
                let next = &next;
                scope.spawn(move || {
                    loop {
                        let index = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        if index >= 300 {
                            break;
                        }
                        let result = edit_item(&json!({
                            "file_path": path,
                            "old_string": format!("k{index:03}=0"),
                            "new_string": format!("k{index:03}=1")
                        }));
                        assert!(!result.is_error, "{result:?}");
                    }
                });
            }
        });
        let edited = std::fs::read_to_string(real.join("a.txt")).unwrap();
        assert_eq!(edited.matches("=1\n").count(), 300);
        #[cfg(windows)]
        std::fs::remove_dir(&alias).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(&alias).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 다른 서버 역할의 자식 프로세스 (환경 변수가 없으면 아무 일도 하지 않는다)
    #[test]
    fn peer_process() {
        let Ok(job) = std::env::var("RUST_FS_MCP_TEST_PEER") else {
            return;
        };
        let job: Value = serde_json::from_str(&job).unwrap();
        let path = job["path"].as_str().unwrap();
        let ready = format!("{path}.{}", job["key"].as_str().unwrap());
        if job["tool"] == "hold" {
            let target = Target::resolve(PathBuf::from(path));
            let _guard = lock_targets(&[&target], LOCK_WAIT).unwrap();
            std::fs::write(&ready, "").unwrap();
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        std::fs::write(&ready, "").unwrap();
        while !std::fs::exists(format!("{path}.go")).unwrap() {
            std::thread::sleep(Duration::from_millis(1));
        }
        let key = job["key"].as_str().unwrap();
        for index in 0..150 {
            let (from, to) = (format!("{key}{index:03}=0"), format!("{key}{index:03}=1"));
            let line = 2 * index + if key == "a" { 1 } else { 2 };
            let result = match job["tool"].as_str().unwrap() {
                "replace-text-block" => handle_replace_text_block(&json!({"items": [
                    { "file_path": path, "old_string": from, "new_string": to }]})),
                "edit-lines-by-number" => handle_edit_lines_by_number(&json!({"items": [
                    { "file_path": path, "start_line": line, "replacement": to }]})),
                _ => crate::tools::fs::handle_replace_pattern_in_files(&json!({"items": [
                    { "file_path": path, "pattern": from, "replacement": to }]})),
            };
            assert!(!result.is_error, "{result:?}");
        }
    }
    fn spawn_peer(path: &std::path::Path, tool: &str, key: &str) -> std::process::Child {
        let job = json!({ "path": path.display().to_string(), "tool": tool, "key": key });
        std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                "tools::fs::edit::tests::peer_process",
            ])
            .env("RUST_FS_MCP_TEST_PEER", job.to_string())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap()
    }
    fn wait_for(path: String) {
        let started = Instant::now();
        while !std::fs::exists(&path).unwrap() {
            assert!(started.elapsed() < Duration::from_secs(60), "{path}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    #[test]
    fn two_processes_keep_every_update() {
        let dir = make_temp_dir("rust-fs-mcp-edit-two-process");
        for tool in [
            "replace-text-block",
            "edit-lines-by-number",
            "replace-pattern-in-files",
        ] {
            let path = dir.join(format!("{tool}.txt"));
            let initial: String = (0..150)
                .map(|index| format!("a{index:03}=0\nb{index:03}=0\n"))
                .collect();
            std::fs::write(&path, initial).unwrap();
            let peers = [spawn_peer(&path, tool, "a"), spawn_peer(&path, tool, "b")];
            wait_for(format!("{}.a", path.display()));
            wait_for(format!("{}.b", path.display()));
            std::fs::write(format!("{}.go", path.display()), "").unwrap();
            for mut peer in peers {
                assert!(peer.wait().unwrap().success(), "{tool}");
            }
            let edited = std::fs::read_to_string(&path).unwrap();
            assert_eq!(edited.matches("=1\n").count(), 300, "{tool}");
            assert_eq!(edited.lines().count(), 300, "{tool}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dead_lock_holder_does_not_block_the_next_server() {
        let dir = make_temp_dir("rust-fs-mcp-edit-dead-holder");
        let path = dir.join("a.txt");
        std::fs::write(&path, "old\n").unwrap();
        let mut holder = spawn_peer(&path, "hold", "held");
        wait_for(format!("{}.held", path.display()));
        let display = path.display().to_string();
        let waiter = std::thread::spawn(move || {
            edit_item(&json!({ "file_path": display, "old_string": "old", "new_string": "new" }))
        });
        std::thread::sleep(Duration::from_millis(200));
        assert!(!waiter.is_finished());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
        holder.kill().unwrap();
        holder.wait().unwrap();
        let result = waiter.join().unwrap();
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn bytes_next_to_a_match_stay() {
        let dir = make_temp_dir("rust-fs-mcp-edit-neighbors");
        let path = dir.join("a.txt");
        let display = path.display().to_string();
        for (before, old, new, after) in [
            // 줄 끝이 아닌 CR
            ("a\rb\n", "b", "X", "a\rX\n"),
            ("a\rb\r\nc\r\n", "b", "X\nY", "a\rX\r\nY\r\nc\r\n"),
            // 파일 맨 앞의 줄바꿈
            ("\nfoo\n", "\nfoo", "bar", "bar\n"),
            ("\n\nfoo\n", "\n", "", "foo"),
        ] {
            std::fs::write(&path, before).unwrap();
            let result = edit_item(&json!({
                "file_path": display, "old_string": old, "new_string": new, "replace_all": true
            }));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), after, "{before:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn payload_file_edited_around_its_use_is_read_in_order() {
        let dir = make_temp_dir("rust-fs-mcp-edit-payload-order");
        let source = dir.join("source.txt");
        let path = dir.join("a.txt");
        std::fs::write(&source, "one").unwrap();
        std::fs::write(&path, "mark\n").unwrap();
        let source = source.display().to_string();
        let batch = handle_replace_text_block(&json!({ "items": [
            { "file_path": source, "old_string": "one", "new_string": "two" },
            { "file_path": path.display().to_string(), "old_string": "mark", "new_string_path": source },
            { "file_path": source, "old_string": "two", "new_string": "three" }
        ] }));
        assert!(!batch.is_error, "{batch:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "three");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn a_failed_write_fails_every_edit_of_the_file() {
        use std::os::windows::fs::OpenOptionsExt;
        // 읽기만 공유하는 핸들: 판독은 되고 교체와 제자리 쓰기는 막힌다
        let dir = make_temp_dir("rust-fs-mcp-edit-commit-failed");
        let path = dir.join("a.txt");
        std::fs::write(&path, "one two\n").unwrap();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap();
        let display = path.display().to_string();
        let batch = handle_replace_text_block(&json!({ "items": [
            { "file_path": display, "old_string": "one", "new_string": "1" },
            { "file_path": display, "old_string": "two", "new_string": "2" }
        ] }));
        let answer = format!("{batch:?}");
        assert!(batch.is_error, "{answer}");
        assert!(!answer.contains("Edited"), "{answer}");
        drop(holder);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one two\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn a_replacement_gets_exactly_one_line_end() {
        let dir = make_temp_dir("rust-fs-mcp-edit-line-end");
        let path = dir.join("a.txt");
        let display = path.display().to_string();
        for (before, start, after, replacement, expected) in [
            ("a\nb\nc\n", 2, false, "X\n", "a\nX\nc\n"),
            ("a\nb\nc\n", 2, false, "X", "a\nX\nc\n"),
            ("a\nb\nc\n", 1, true, "X\n", "a\nX\nb\nc\n"),
            ("a\r\nb\r\n", 1, false, "X\n", "X\r\nb\r\n"),
            ("a\r\nb\r\n", 1, true, "X\r\n", "a\r\nX\r\nb\r\n"),
            // 끝 개행 없는 파일에 빈 삽입
            ("a\nb", 2, true, "", "a\nb"),
            // 빈 파일의 1번 줄은 삽입만
            ("", 1, true, "X", "X\n"),
        ] {
            std::fs::write(&path, before).unwrap();
            let result = edit_lines_item(&json!({
                "file_path": display, "start_line": start, "after": after, "replacement": replacement
            }));
            assert!(!result.is_error, "{result:?}");
            let written = std::fs::read_to_string(&path).unwrap();
            assert_eq!(written, expected, "{before:?} {replacement:?}");
        }
        std::fs::write(&path, "").unwrap();
        let refused = edit_lines_item(&json!({
            "file_path": display, "start_line": 1, "replacement": "X"
        }));
        assert!(refused.is_error, "{refused:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn same_file_in_another_letter_case_keeps_the_edit_order() {
        let dir = make_temp_dir("rust-fs-mcp-edit-case");
        let path = dir.join("Sample.txt");
        std::fs::write(&path, "one\n").unwrap();
        let plain = path.display().to_string();
        let lower = dir.join("sample.txt").display().to_string();
        let result = handle_replace_text_block(&json!({ "items": [
            { "file_path": plain, "old_string": "one", "new_string": "two" },
            { "file_path": lower, "old_string": "two", "new_string": "three" },
            { "file_path": plain, "old_string": "three", "new_string": "four" }
        ] }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(
            result.structured.as_ref().unwrap()["failedCount"],
            0,
            "{result:?}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "four\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

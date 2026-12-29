//! common.rs
//! tools::args::common
//!
//! Argument readers and path rules shared by the fs / git / search / web tool domains.
//!

use crate::core::args_ref::read_text_slice;
use crate::core::config::{describe_nearby, ensure_path_allowed};
use serde_json::Value;
use std::path::{Path, PathBuf};

// 1. Argument readers ---------------------------------------------------------
pub(in crate::tools) fn bool_field(value: &Value, key: &str, default: bool) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(default)
}
pub(in crate::tools) fn item_content(
    item: &Value,
    inline_key: &str,
    path_key: &str,
) -> Result<String, String> {
    if let Some(path) = item.get(path_key).and_then(Value::as_str) {
        let path = readable_path(path)?;
        // 스키마 키는 `<inline_key>_offset/_length`. replacement 등 string/content 미포함 키도 포함.
        let offset_key = format!("{inline_key}_offset");
        let length_key = format!("{inline_key}_length");
        let offset = item.get(&offset_key).and_then(Value::as_u64).unwrap_or(0) as usize;
        let length = item
            .get(&length_key)
            .and_then(Value::as_u64)
            .map(|value| value as usize);
        let mut text = read_text_slice(&path, offset, length).map_err(|error| {
            if path.exists() {
                return error;
            }
            format!(
                "Path does not exist: {}{}",
                path.display(),
                describe_nearby(&path)
            )
        })?;
        // 파일 전체를 담는 content 외에는 저장용 BOM 제거
        if offset == 0 && inline_key != "content" && text.starts_with('\u{FEFF}') {
            text.drain(..'\u{FEFF}'.len_utf8());
        }
        return Ok(text);
    }
    item.get(inline_key)
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("{inline_key} or {path_key} is required"))
}
// 2. Text and path rules ------------------------------------------------------
// 읽을 대상의 경로 (URL은 맞는 도구 안내)
pub(in crate::tools) fn readable_path(path: &str) -> Result<PathBuf, String> {
    let is_url = ["http://", "https://"].iter().any(|scheme| {
        path.get(..scheme.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(scheme))
    });
    if is_url {
        return Err(format!(
            "{path} is a URL, not a path; read it with fetch-page-text or with read-whole-files and isUrl: true, or save it with download-url-to-file"
        ));
    }
    ensure_path_allowed(path)
}
pub(in crate::tools) fn char_byte_index(text: &str, offset: usize) -> usize {
    if offset == 0 {
        return 0;
    }
    text.char_indices()
        .nth(offset)
        .map(|(index, _)| index)
        .unwrap_or(text.len())
}
// 검색 루트가 기본 제외 대상 디렉터리 내부인지 판별(명시 탐색 의도는 존중). show-folder-tree도 공유.
pub(in crate::tools) fn path_in_heavy_dir(path: &Path) -> bool {
    path.components().any(|component| {
        let text = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        text == "node_modules" || text == "target" || text == ".git"
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{plant_missing_paths, resolve_path};
    use crate::tools::fs::handle_write_file;
    use serde_json::json;
    use std::{env, fs, process};

    fn make_root(name: &str) -> PathBuf {
        let root = env::temp_dir().join(format!("rust-fs-mcp-payload-{name}-{}", process::id()));
        fs::create_dir_all(&root).unwrap();
        resolve_path(root).unwrap()
    }
    #[test]
    fn missing_payload_file_names_the_likely_place() {
        let root = make_root("missing");
        for (missing, hint) in plant_missing_paths(&root) {
            let item = json!({ "old_string_path": missing.display().to_string() });
            let error = item_content(&item, "old_string", "old_string_path").unwrap_err();
            let start = format!(
                "Path does not exist: {}; nearest existing folder: {}",
                missing.display(),
                root.display()
            );
            assert!(
                error.starts_with(&start) && error.contains(&hint),
                "{error}"
            );
        }

        // 있는 파일의 읽기 오류 유지
        let broken = root.join("broken.txt");
        fs::write(&broken, [0xFFu8, 0xFF, b'a']).unwrap();
        let item = json!({ "sql_path": broken.display().to_string() });
        assert_eq!(
            item_content(&item, "sql", "sql_path").unwrap_err(),
            format!(
                "Failed to read {}: stream did not contain valid UTF-8",
                broken.display()
            )
        );
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn url_sent_as_a_path_names_the_call_that_works() {
        for url in ["https://example.com/a", "HTTP://example.com"] {
            let error = readable_path(url).unwrap_err();
            assert!(
                error.starts_with(url)
                    && error.contains("fetch-page-text")
                    && error.contains("isUrl: true"),
                "{error}"
            );
        }
        for path in ["https.txt", "http:/a", "한글/https://a"] {
            assert!(readable_path(path).is_ok(), "{path}");
        }
    }
    #[test]
    fn new_target_file_gets_no_hint() {
        let root = make_root("target");
        let [(created, _), (blocked, _), (payload, hint)] = plant_missing_paths(&root);
        // 본문 파일만 안내
        let refused = handle_write_file(&json!({
            "items": [{
                "path": blocked.display().to_string(),
                "content_path": payload.display().to_string()
            }]
        }));
        let text = refused.content[0]["text"].as_str().unwrap();
        let start = format!("Path does not exist: {}; nearest", payload.display());
        assert!(refused.is_error, "{text}");
        assert!(text.contains(&start) && text.contains(&hint), "{text}");
        assert!(!blocked.exists());

        // 새 대상 파일은 안내 없음
        let written = handle_write_file(&json!({
            "items": [{ "path": created.display().to_string(), "content": "new" }]
        }));
        let text = written.content[0]["text"].as_str().unwrap();
        assert!(!written.is_error, "{text}");
        assert!(!text.contains("nearest existing folder"), "{text}");
        assert_eq!(fs::read_to_string(&created).unwrap(), "new");
        fs::remove_dir_all(&root).unwrap();
    }
}

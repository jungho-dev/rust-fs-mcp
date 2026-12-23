//! args_ref.rs
//! core::call::args_ref
//!
//! Resolver for large JSON argument indirection via args_path / args_offset / args_length.
//! Reads a slice from a file so tool handlers see the same input shape as an inline argument.
//!

use crate::core::config::{describe_nearby, resolve_path};
use serde_json::{Map, Value};
use std::fs::File;
use std::io::{BufReader, Read};
use std::path::Path;

const READ_SLICE_CHUNK: usize = 64 * 1024;

// 1. Resolve tool args reference -----------------------------------------------------------
// - 인라인 키가 파일의 같은 키를 덮음
pub fn resolve_tool_args(args: Option<Value>) -> Result<Value, String> {
    // 1. 참조 키 분리 (null, 빈 경로 = 미지정)
    let mut map = match args {
        Some(Value::Object(map)) => map,
        other => return Ok(other.unwrap_or(Value::Object(Map::new()))),
    };
    map.retain(|_, value| !value.is_null());
    let args_path = map.remove("args_path").filter(|path| path != "");
    let mut slice = [0, usize::MAX];
    for (bound, key) in slice.iter_mut().zip(["args_offset", "args_length"]) {
        let Some(value) = map.remove(key) else {
            continue;
        };
        *bound = whole_number(&value)
            .and_then(|number| usize::try_from(number).ok())
            .ok_or_else(|| format!("{key} must be a non-negative integer"))?;
    }
    let [offset, length] = slice;
    let Some(args_path) = args_path else {
        if offset > 0 {
            return Err("args_offset works only with args_path".to_string());
        }
        return Ok(Value::Object(map));
    };
    let Some(args_path) = args_path.as_str() else {
        return Err("args_path must be a string".to_string());
    };

    // 실사용 오류: 대상 경로/디렉터리를 args_path에 넘기는 오용. 인자 JSON 파일만 허용.
    let path = resolve_path(args_path)?;
    if path.is_dir() {
        return Err(format!(
            "args_path must be a UTF-8 JSON file containing the complete tool arguments, not a target path: {args_path}. Put the target in the tool's own fields (path/items/paths)"
        ));
    }

    // 2. 파일 인자
    let length = (length < usize::MAX).then_some(length);
    let mut args_text = read_text_slice(&path, offset, length).map_err(|error| {
        let reason = if path.exists() {
            error
        } else {
            format!("Path does not exist: {}{}", path.display(), describe_nearby(&path))
        };
        format!("{reason} (args_path must point to an existing JSON file holding the full arguments; to target a file or directory use the tool's own path fields)")
    })?;
    // 저장용 BOM 은 JSON 이 아님
    if offset == 0 && args_text.starts_with('\u{FEFF}') {
        args_text.drain(..'\u{FEFF}'.len_utf8());
    }
    let parsed: Value = serde_json::from_str(&args_text)
        .map_err(|error| format!("args_path must contain valid JSON: {error}"))?;
    let nested = ["args_path", "args_offset", "args_length"];
    if let Some(key) = nested.iter().find(|key| parsed.get(**key).is_some()) {
        return Err(format!("{key} is not allowed inside the args_path file"));
    }
    if map.is_empty() {
        return Ok(parsed);
    }

    // 3. 인라인 덮어쓰기
    let Value::Object(mut parsed_map) = parsed else {
        return Err(
            "args_path JSON must be an object when inline overrides are provided".to_string(),
        );
    };
    parsed_map.extend(map);
    Ok(Value::Object(parsed_map))
}
// 2. Read text slice -----------------------------------------------------------------------
pub fn read_text_slice(
    path: impl AsRef<Path>,
    offset: usize,
    length: Option<usize>,
) -> Result<String, String> {
    if length == Some(0) {
        return Ok(String::new());
    }
    let path = path.as_ref();
    let file =
        File::open(path).map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    let mut reader = BufReader::with_capacity(READ_SLICE_CHUNK, file);
    let mut buffer = [0u8; READ_SLICE_CHUNK];
    let mut pending = Vec::new();
    let mut skip = offset;
    let mut take = length;
    let mut result = String::new();

    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        if pending.is_empty() && buffer[..read].is_ascii() {
            // 고속 경로가 청크를 이미 소비함. take 미소진이면 다음 청크로 진행.
            if append_ascii_slice(&buffer[..read], &mut skip, &mut take, &mut result) {
                return Ok(result);
            }
            continue;
        }
        pending.extend_from_slice(&buffer[..read]);
        let valid_end = match std::str::from_utf8(&pending) {
            Ok(_) => pending.len(),
            Err(error) if error.error_len().is_none() => error.valid_up_to(),
            Err(_) => {
                return Err(format!(
                    "Failed to read {}: stream did not contain valid UTF-8",
                    path.display()
                ));
            }
        };
        let text = std::str::from_utf8(&pending[..valid_end]).unwrap();
        if append_text_slice(text, &mut skip, &mut take, &mut result) {
            return Ok(result);
        }
        let remaining = pending[valid_end..].to_vec();
        pending.clear();
        pending.extend_from_slice(&remaining);
    }
    if !pending.is_empty() {
        return Err(format!(
            "Failed to read {}: stream did not contain valid UTF-8",
            path.display()
        ));
    }
    Ok(result)
}
fn append_ascii_slice(
    bytes: &[u8],
    skip: &mut usize,
    take: &mut Option<usize>,
    result: &mut String,
) -> bool {
    let start = (*skip).min(bytes.len());
    *skip -= start;
    if *skip > 0 {
        return false;
    }
    let available = bytes.len() - start;
    let count = match take {
        Some(remaining) => {
            let count = (*remaining).min(available);
            *remaining -= count;
            count
        }
        None => available,
    };
    if count > 0 {
        result.push_str(std::str::from_utf8(&bytes[start..start + count]).unwrap());
    }
    matches!(take, Some(0))
}
fn append_text_slice(
    text: &str,
    skip: &mut usize,
    take: &mut Option<usize>,
    result: &mut String,
) -> bool {
    for ch in text.chars() {
        if *skip > 0 {
            *skip -= 1;
            continue;
        }
        if let Some(remaining) = take {
            if *remaining == 0 {
                return true;
            }
            result.push(ch);
            *remaining -= 1;
            if *remaining == 0 {
                return true;
            }
        } else {
            result.push(ch);
        }
    }
    false
}
// 3. Whole number -------------------------------------------------------------
// - "3", 3.0 허용, 음수와 소수는 None
pub fn whole_number(value: &Value) -> Option<u64> {
    if let Some(number) = value.as_u64() {
        return Some(number);
    }
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => match text.trim().parse::<u64>() {
            Ok(number) => return Some(number),
            Err(_) => text.trim().parse::<f64>().ok()?,
        },
        _ => return None,
    };
    let exact = number.fract() == 0.0 && (0.0..=9_007_199_254_740_992.0).contains(&number);
    exact.then_some(number as u64)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::plant_missing_paths;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn resolves_inline_args() {
        let args = resolve_tool_args(Some(json!({"x": 1}))).unwrap();
        assert_eq!(args["x"], 1);
    }
    #[test]
    fn reference_keys_apply_or_refuse() {
        // 1. 참조 없는 구간, 빈 경로
        let args = json!({ "x": 1, "args_path": "", "args_offset": 0, "args_length": null });
        assert_eq!(resolve_tool_args(Some(args)).unwrap(), json!({ "x": 1 }));
        assert!(resolve_tool_args(Some(json!({ "x": 1, "args_offset": 3 }))).is_err());

        // 2. 문자열 구간, null 인라인 키
        let file = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("args-ref-{}.json", std::process::id()));
        fs::write(&file, "##{\"x\":1,\"y\":2}").unwrap();
        let args = json!({ "args_path": file, "args_offset": "2", "x": null, "y": 3 });
        let resolved = resolve_tool_args(Some(args));
        let broken = resolve_tool_args(Some(json!({ "args_path": file, "args_offset": "two" })));
        fs::remove_file(&file).unwrap();
        assert_eq!(resolved.unwrap(), json!({ "x": 1, "y": 3 }));
        assert!(broken.unwrap_err().contains("args_offset"));
    }
    #[test]
    fn args_file_may_start_with_a_utf8_bom() {
        let file = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("args-ref-bom-{}.json", std::process::id()));
        fs::write(&file, "\u{FEFF}{\"x\":\"한글\"}").unwrap();
        let whole = resolve_tool_args(Some(json!({ "args_path": file })));
        let sliced = resolve_tool_args(Some(json!({ "args_path": file, "args_offset": 1 })));
        fs::remove_file(&file).unwrap();
        assert_eq!(whole.unwrap(), json!({ "x": "한글" }));
        assert_eq!(sliced.unwrap(), json!({ "x": "한글" }));
    }
    #[test]
    fn missing_args_file_names_the_likely_place() {
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("args-ref-missing-{}", std::process::id()));
        for (missing, hint) in plant_missing_paths(&root) {
            let error = resolve_tool_args(Some(json!({ "args_path": missing }))).unwrap_err();
            let start = format!("Path does not exist: {}", missing.display());
            assert!(error.starts_with(&start), "{error}");
            assert!(error.contains(&hint), "{error}");
            assert!(error.contains("args_path must point to"), "{error}");
        }
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn reads_text_slice_by_char_offset() {
        let path = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-args-slice-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::write(&path, "ab한글cd").unwrap();

        let sliced = read_text_slice(&path, 2, Some(2)).unwrap();
        assert_eq!(sliced, "한글");

        fs::remove_file(path).unwrap();
    }
    #[test]
    fn reads_ascii_slice_fast_path() {
        let path = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-args-ascii-slice-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        fs::write(&path, "abcdef").unwrap();

        let sliced = read_text_slice(&path, 2, Some(3)).unwrap();
        assert_eq!(sliced, "cde");

        fs::remove_file(path).unwrap();
    }
}

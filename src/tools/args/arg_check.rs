//! arg_check.rs
//! tools::args::arg_check
//!
//! Checks arguments against the tool's own input schema and names the key, the accepted form, and the closest valid key when it refuses.
//!

use crate::core::args_ref::whole_number;
use serde_json::{Map, Value, json};
use similar::get_close_matches;

const CLOSE_KEY_RATIO: f32 = 0.7;
const SHOWN_CHARS: usize = 40;
const LINE_KEYS: [&str; 6] = [
    "limit",
    "start_line",
    "end_line",
    "line_count",
    "tail_lines",
    "lines",
];
const ENUM_ALIASES: [(&str, &str); 10] = [
    ("f", "file"),
    ("d", "directory"),
    ("dir", "directory"),
    ("folder", "directory"),
    ("l", "symlink"),
    ("md", "markdown"),
    ("txt", "text"),
    ("article", "readability"),
    ("readable", "readability"),
    ("ddg", "duckduckgo"),
];

pub(super) type Fields = Map<String, Value>;

// 1. Object fields ------------------------------------------------------------
// - 오류는 키 경로로 시작, 호출부가 items[N]. 을 앞에 붙임
pub(super) fn check_fields(
    tool_name: &str,
    fields: &mut Fields,
    schema: &Value,
    shared: Option<&Fields>,
) -> Result<(), String> {
    // 1. 키, 값 형식
    let properties = schema["properties"].as_object();
    for (key, value) in fields.iter_mut() {
        let Some(rule) = properties.and_then(|known| known.get(key)) else {
            return Err(describe_unknown_key(tool_name, key, properties, shared));
        };
        check_value(tool_name, key, value, rule).map_err(|reason| format!("{key}{reason}"))?;
    }

    // 2. 필수 키
    for key in schema["required"].as_array().into_iter().flatten() {
        let key = key.as_str().unwrap_or_default();
        let state = match fields.get(key) {
            None => "missing",
            Some(Value::String(text)) if text.is_empty() => "empty",
            Some(_) => continue,
        };
        return Err(format!("{key} is {state}; send {}", example_of(schema)));
    }

    // 3. 빈 경로 항목
    let paths = fields.get("paths").and_then(Value::as_array);
    if let Some(index) = paths.and_then(|paths| paths.iter().position(|path| path == "")) {
        return Err(format!("paths[{index}] is empty; send a path"));
    }
    Ok(())
}
fn check_value(
    tool_name: &str,
    key: &str,
    value: &mut Value,
    schema: &Value,
) -> Result<(), String> {
    match schema["type"].as_str().unwrap_or_default() {
        "string" => {
            let Some(text) = value.as_str() else {
                return Err(format!(" must be a string, not {}", describe_value(value)));
            };
            let Some(choices) = schema["enum"].as_array() else {
                return Ok(());
            };
            if choices.iter().any(|choice| choice == text) {
                return Ok(());
            }
            let alias = ENUM_ALIASES
                .iter()
                .find(|(from, _)| from.eq_ignore_ascii_case(text))
                .map_or(text, |(_, to)| to);
            let choice = choices
                .iter()
                .find(|choice| choice.as_str().is_some_and(|name| same_name(name, alias)));
            let Some(choice) = choice else {
                let choices: Vec<&str> = choices.iter().filter_map(Value::as_str).collect();
                let choices = choices.join("|");
                let text: String = text.chars().take(SHOWN_CHARS).collect();
                return Err(format!(": Unknown {key} '{text}' (use {choices})"));
            };
            *value = choice.clone();
        }
        "boolean" => {
            let Some(flag) = flag_value(value) else {
                return Err(format!(
                    " must be true or false, not {}",
                    describe_value(value)
                ));
            };
            *value = Value::Bool(flag);
        }
        kind @ ("integer" | "number") => {
            // 핸들러는 정수만 읽음 (제한 시간 소수 = 올림)
            let fraction = value
                .as_f64()
                .filter(|size| kind == "number" && *size > 0.0);
            let rounded = fraction.map(|size| json!(size.ceil()));
            let number = whole_number(value).or_else(|| whole_number(rounded.as_ref()?));
            let Some(number) = number else {
                return Err(format!(
                    " must be a whole number, 0 or more, not {}",
                    describe_value(value)
                ));
            };
            if let Some(minimum) = schema["minimum"].as_u64().filter(|limit| number < *limit) {
                return Err(format!(" must be at least {minimum}, not {number}"));
            }
            if let Some(maximum) = schema["maximum"].as_u64().filter(|limit| number > *limit) {
                return Err(format!(" must be at most {maximum}, not {number}"));
            }
            *value = Value::from(number);
        }
        "array" => {
            let Value::Array(entries) = value else {
                return Err(format!(
                    " must be an array such as {}, not {}",
                    example_value(schema),
                    describe_value(value)
                ));
            };
            let count = entries.len() as u64;
            if count == 0 && schema["minItems"].as_u64() > Some(0) {
                return Err(format!(" is empty; send {}", example_value(schema)));
            }
            if let Some(maximum) = schema["maxItems"].as_u64().filter(|limit| count > *limit) {
                return Err(format!(" holds {count} entries; the limit is {maximum}"));
            }
            for (index, entry) in entries.iter_mut().enumerate() {
                check_value(tool_name, key, entry, &schema["items"])
                    .map_err(|reason| format!("[{index}]{reason}"))?;
            }
        }
        "object" => {
            let Value::Object(fields) = value else {
                return Err(format!(" must be an object, not {}", describe_value(value)));
            };
            if schema["properties"].is_object() {
                check_fields(tool_name, fields, schema, None)
                    .map_err(|reason| format!(".{reason}"))?;
            }
        }
        _ => {}
    }
    Ok(())
}
// 2. Tolerant readers ---------------------------------------------------------
pub(super) fn flag_value(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) if text.eq_ignore_ascii_case("true") => Some(true),
        Value::String(text) if text.eq_ignore_ascii_case("false") => Some(false),
        _ => None,
    }
}
pub(super) fn same_name(left: &str, right: &str) -> bool {
    let letters = |text: &str| -> Vec<u8> {
        text.bytes()
            .filter(|byte| !matches!(byte, b'_' | b'-'))
            .map(|byte| byte.to_ascii_lowercase())
            .collect()
    };
    letters(left) == letters(right)
}
// 3. Refusal wording ----------------------------------------------------------
pub(super) fn describe_value(value: &Value) -> String {
    match value {
        Value::Array(_) => "an array".to_string(),
        Value::Object(_) => "an object".to_string(),
        Value::String(text) if text.chars().nth(SHOWN_CHARS).is_some() => {
            let head: String = text.chars().take(SHOWN_CHARS).collect();
            format!("{}...", Value::String(head))
        }
        other => other.to_string(),
    }
}
fn describe_unknown_key(
    tool_name: &str,
    key: &str,
    properties: Option<&Fields>,
    shared: Option<&Fields>,
) -> String {
    let mut known: Vec<&str> = properties
        .into_iter()
        .chain(shared)
        .flat_map(Map::keys)
        .map(String::as_str)
        .filter(|name| !name.starts_with("args_"))
        .collect();
    if known.contains(&"tail_lines") {
        known.push("end_line");
    }
    known.sort_unstable();
    known.dedup();
    if let Some(close) = get_close_matches(key, &known, 1, CLOSE_KEY_RATIO).first() {
        return format!("{key} is not a {tool_name} option; did you mean {close}?");
    }
    let line_range = matches!(tool_name, "read-whole-files" | "search-file-contents")
        && LINE_KEYS.iter().any(|name| same_name(name, key));
    let advice = if line_range {
        "for a line range use read-file-lines; "
    } else {
        ""
    };
    format!(
        "{key} is not a {tool_name} option; {advice}accepted: {}",
        known.join(", ")
    )
}
pub(super) fn example_of(schema: &Value) -> String {
    // 1. 필수 키, 본문 키
    let properties = schema["properties"].as_object();
    let required = schema["required"].as_array().into_iter().flatten();
    let mut keys: Vec<&str> = required.filter_map(Value::as_str).collect();
    let names = properties.into_iter().flat_map(Map::keys);
    let bodies = names.filter_map(|key| payload_key(key, properties));
    keys.extend(bodies);

    // 2. 필수 키 없는 도구
    let fallback = ["paths", "path", "query", "url"];
    if keys.is_empty() {
        let named = |key: &&&str| properties.is_some_and(|known| known.contains_key(**key));
        keys.extend(fallback.iter().find(named));
    }
    let fields: Vec<String> = keys
        .iter()
        .map(|key| format!("\"{key}\":{}", example_value(&schema["properties"][*key])))
        .collect();
    format!("{{{}}}", fields.join(","))
}
fn example_value(schema: &Value) -> String {
    match schema["type"].as_str().unwrap_or_default() {
        "integer" | "number" => "1".to_string(),
        "boolean" => "true".to_string(),
        "array" if schema["items"]["type"] == "array" => "[[\"GET\",\"key\"]]".to_string(),
        "array" => format!("[{}]", example_value(&schema["items"])),
        "object" if schema["properties"].is_object() => example_of(schema),
        "object" => "{}".to_string(),
        _ => "\"...\"".to_string(),
    }
}
// 4. Payload pairs ------------------------------------------------------------
// - content_path -> content, messagePath -> message (인라인 키도 스키마에 있을 때만)
pub(super) fn payload_key<'a>(path_key: &'a str, properties: Option<&Fields>) -> Option<&'a str> {
    let inline = path_key
        .strip_suffix("_path")
        .or_else(|| path_key.strip_suffix("Path"))?;
    properties?.contains_key(inline).then_some(inline)
}

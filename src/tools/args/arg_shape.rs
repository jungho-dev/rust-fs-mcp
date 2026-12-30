//! arg_shape.rs
//! tools::args::arg_shape
//!
//! Repairs flat calls, key spellings, and string-marshaled values, then refuses whatever the tool's input schema does not accept.
//! A call's `root` is joined to its relative paths here, so no handler sees it.
//!

use super::arg_check::{
    Fields, check_fields, describe_value, example_of, flag_value, payload_key, same_name,
};
use crate::core::args_ref::whole_number;
use crate::protocol::catalog::input_schema;
use serde_json::{Value, json};
use std::path::{Component, Path};
use std::sync::LazyLock;

// 스키마에 뒤쪽 키가 있을 때만 적용
const KEY_ALIASES: [(&str, &str); 23] = [
    ("file_path", "path"),
    ("path", "file_path"),
    ("from", "source"),
    ("to", "destination"),
    ("overwrite", "force"),
    ("glob", "filePattern"),
    ("include", "filePattern"),
    ("maxDepth", "depth"),
    ("depth", "maxDepth"),
    ("detailed", "details"),
    ("format", "dump"),
    ("maxChars", "length"),
    ("cwd", "root"),
    ("base", "root"),
    ("baseDir", "root"),
    // rg -A, -B, -C
    ("A", "afterLines"),
    ("afterContext", "afterLines"),
    ("B", "beforeLines"),
    ("beforeContext", "beforeLines"),
    ("C", "contextLines"),
    ("context", "contextLines"),
    // rg -v
    ("v", "invertMatch"),
    ("invert", "invertMatch"),
];
// root 를 앞에 붙이는 항목 키
const ROOTED_KEYS: [&str; 7] = [
    "path",
    "file_path",
    "content_path",
    "old_string_path",
    "new_string_path",
    "replacement_path",
    "pattern_path",
];
// run-sqlite-sql 전용 path 별칭 (run-redis-command의 db는 자기 옵션)
const SQLITE_PATH_KEYS: [&str; 4] = ["database", "db", "file", "db_path"];
const MODE_FLAGS: [&str; 2] = ["append", "literal"];
// 배치 도구의 최상위 대상 키
const TARGET_LISTS: [&str; 3] = ["items", "paths", "queries"];
const TARGET_NAMES: [&str; 7] = [
    "path",
    "file_path",
    "source",
    "destination",
    "url",
    "query",
    "html",
];

// paths 전용 도구도 항목 단위로 정리한 뒤 paths로 되돌림
static PATH_ITEM: LazyLock<Value> = LazyLock::new(
    || json!({"type": "object", "properties": {"path": {"type": "string"}}, "required": ["path"]}),
);

// 1. Arg shape absorption -----------------------------------------------------
// - 뜻이 확실한 모양만 고침, 나머지는 실행 전에 거부
pub(in crate::tools) fn absorb_arg_shape(tool_name: &str, args: Value) -> Result<Value, String> {
    let Some(schema) = input_schema(tool_name) else {
        return Ok(args);
    };
    let Value::Object(mut map) = args else {
        return Err(format!(
            "Nothing ran: arguments must be one JSON object such as {}",
            example_of(schema)
        ));
    };
    settle_args(tool_name, schema, &mut map).map_err(|reason| format!("Nothing ran: {reason}"))?;
    Ok(Value::Object(map))
}
fn settle_args(tool_name: &str, schema: &'static Value, map: &mut Fields) -> Result<(), String> {
    // 1. 스키마의 항목 모양
    let own = &schema["properties"];
    let paths_only = !own["paths"].is_null() && own["items"].is_null() && own["path"].is_null();
    let item_schema = if paths_only {
        &*PATH_ITEM
    } else {
        &own["items"]["items"]
    };
    let item_keys = item_schema["properties"].as_object();
    let own_keys = own.as_object();
    tidy_fields(tool_name, map, own_keys, item_keys)?;

    // 2. 단일 호출 도구 (한 항목 items는 펼침)
    let Some(item_keys) = item_keys else {
        let wrapped = match map.get("items") {
            Some(Value::Array(items)) => items.len() == 1 && items[0].is_object(),
            other => other.is_some_and(Value::is_object),
        };
        if wrapped && let Some(items) = map.remove("items") {
            let single = match items {
                Value::Array(mut items) => items.pop().unwrap_or_default(),
                single => single,
            };
            let Value::Object(mut single) = single else {
                return Err("items[0] must be an object".to_string());
            };
            tidy_fields(tool_name, &mut single, own_keys, None)?;
            for (key, value) in single {
                put_once(map, &key, value, &key)?;
            }
        }
        settle_payloads(tool_name, map, schema, &[])?;
        return check_fields(tool_name, map, schema, None);
    };

    // 3. 대상이 따로 있을 때의 빈 대상 키 (빈 이름은 목록이 있을 때만 버림)
    drop_blank(map, &TARGET_NAMES, &TARGET_LISTS);
    drop_blank(map, &TARGET_LISTS, &TARGET_LISTS);
    drop_blank(map, &TARGET_LISTS, &TARGET_NAMES);

    // 4. 최상위의 항목 키 분리 (delete-path-permanently 플래그는 핸들러가 항목만 읽음)
    let loose_keys: Vec<&String> = item_keys
        .keys()
        .filter(|key| own[key.as_str()].is_null() || tool_name == "delete-path-permanently")
        .filter(|key| map.contains_key(key.as_str()))
        .collect();
    let mut loose = Fields::new();
    for key in loose_keys {
        loose.extend(map.remove_entry(key));
    }
    if item_keys.contains_key("tail_lines") {
        loose.extend(map.remove_entry("end_line"));
    }

    // 5. paths를 항목으로
    let listed = map.contains_key("items");
    let mut entries: Vec<Value> = Vec::new();
    let takes_paths = item_keys.contains_key("path") && !item_keys.contains_key("content");
    let fold_paths = takes_paths
        && map.get("paths").is_some_and(Value::is_array)
        && (listed
            || !loose.is_empty()
            || tool_name == "delete-path-permanently"
            || own["paths"].is_null());
    if fold_paths && let Some(Value::Array(paths)) = map.remove("paths") {
        if paths.is_empty() {
            return Err(format!("paths is empty; send {}", example_of(schema)));
        }
        for (index, path) in paths.into_iter().enumerate() {
            if !path.as_str().is_some_and(|text| !text.is_empty()) {
                let found = describe_value(&path);
                return Err(format!("paths[{index}] must be a path string, not {found}"));
            }
            entries.push(json!({ "path": path }));
        }
    }

    // 6. items 목록 (단일 객체, 경로 문자열 허용)
    let sole_key = match item_schema["required"].as_array().map(Vec::as_slice) {
        Some([Value::String(key)]) => Some(key),
        _ => None,
    };
    let items = match map.remove("items") {
        None => Vec::new(),
        Some(Value::Array(items)) => items,
        Some(single @ Value::Object(_)) => vec![single],
        Some(other) => {
            let (example, found) = (example_of(item_schema), describe_value(&other));
            return Err(format!(
                "items must be an array such as [{example}], not {found}"
            ));
        }
    };
    if listed && items.is_empty() {
        return Err(format!(
            "items is empty; send [{}]",
            example_of(item_schema)
        ));
    }
    for (index, item) in items.into_iter().enumerate() {
        let item = match (item, sole_key) {
            (item @ Value::Object(_), _) => item,
            (Value::String(text), Some(key)) => json!({ key: text }),
            (other, _) => {
                let (example, found) = (example_of(item_schema), describe_value(&other));
                return Err(format!(
                    "items[{index}] must be an object such as {example}, not {found}"
                ));
            }
        };
        entries.push(item);
    }
    let flat = entries.is_empty() && !loose.is_empty() && !map.contains_key("paths");
    if flat {
        entries.push(Value::Object(std::mem::take(&mut loose)));
    }

    // 7. 항목마다 정리와 검사
    for (index, entry) in entries.iter_mut().enumerate() {
        let Value::Object(item) = entry else {
            continue;
        };
        let settled = settle_item(tool_name, item, map, &loose, schema, item_schema);
        let place = if flat {
            String::new()
        } else {
            format!("items[{index}].")
        };
        settled.map_err(|reason| format!("{place}{reason}"))?;
    }

    // 8. 결과 배치와 최상위 검사
    if paths_only && !entries.is_empty() {
        let paths = entries.iter_mut().map(|entry| entry["path"].take());
        map.insert("paths".to_string(), Value::Array(paths.collect()));
    } else if !entries.is_empty() {
        map.insert("items".to_string(), Value::Array(entries));
    }
    check_fields(tool_name, map, schema, Some(item_keys))?;

    // 9. 대상 없음
    let targets = ["items", "paths", "queries", "query", "url"];
    if !targets.iter().any(|key| map.contains_key(*key)) {
        let example = if paths_only {
            example_of(schema)
        } else {
            format!("{{\"items\":[{}]}}", example_of(item_schema))
        };
        return Err(format!("no target was given; send {example}"));
    }

    // 10. 기준 폴더 결합
    join_root(map)
}
// 2. One item -----------------------------------------------------------------
fn settle_item(
    tool_name: &str,
    item: &mut Fields,
    map: &mut Fields,
    loose: &Fields,
    schema: &Value,
    item_schema: &Value,
) -> Result<(), String> {
    // 1. 키 이름
    let own = &schema["properties"];
    let item_keys = item_schema["properties"].as_object();
    tidy_fields(tool_name, item, item_keys, own.as_object())?;

    // 2. items 옆 옵션 = 모든 항목에 적용
    for (key, value) in loose {
        if item.get(key).is_some_and(|present| present != value) {
            return Err(format!(
                "{key} differs from the top-level {key}; send it in one place"
            ));
        }
        item.entry(key.as_str()).or_insert_with(|| value.clone());
    }

    // 3. 항목에 든 root 는 그 항목에만
    let takes_root = !own["root"].is_null() && item.get("root").is_some_and(Value::is_string);
    let item_root = takes_root.then(|| item.remove("root")).flatten();
    if let Some(root) = &item_root
        && let Some(shared) = map.get("root")
        && shared != root
    {
        return Err("root differs from the top-level root; send it in one place".to_string());
    }

    // 4. 최상위 전용 옵션 올림
    let raised: Vec<String> = item
        .keys()
        .filter(|key| item_keys.is_some_and(|known| !known.contains_key(*key)))
        .filter(|key| !own[key.as_str()].is_null() && !key.starts_with("args_"))
        .filter(|key| own[key.as_str()]["type"] != "array")
        .cloned()
        .collect();
    for key in raised {
        let Some(value) = item.remove(&key) else {
            continue;
        };
        put_once(map, &key, value, &key)?;
    }

    // 5. path 없는 검색 항목 = root 전체
    let searches = matches!(
        tool_name,
        "search-file-contents" | "find-paths-by-attributes"
    );
    let root = item_root.as_ref().or(map.get("root"));
    if searches && root.is_some_and(|root| root != "") {
        item.entry("path").or_insert_with(|| json!("."));
    }

    // 6. 줄 범위, 본문 참조, 형식
    if item_keys.is_some_and(|known| known.contains_key("tail_lines")) {
        settle_line_window(item)?;
    }
    let outer_strays: Vec<&str> = map
        .keys()
        .map(String::as_str)
        .filter(|key| own[*key].is_null())
        .collect();
    settle_payloads(tool_name, item, item_schema, &outer_strays)?;
    check_fields(tool_name, item, item_schema, None)?;

    // 7. 자기 기준 폴더 결합
    if let Some(root) = item_root.as_ref().and_then(Value::as_str)
        && let Some(root) = base_folder(root)?
    {
        join_item(root, item);
    }
    Ok(())
}
// 3. Key names and marshaled values -------------------------------------------
fn tidy_fields(
    tool_name: &str,
    fields: &mut Fields,
    own: Option<&Fields>,
    other: Option<&Fields>,
) -> Result<(), String> {
    // 1. null = 미지정
    fields.retain(|_, value| !value.is_null());

    // 2. 키 이름 (표기 차이, 별칭)
    let rule_of = |key: &str| {
        own.and_then(|known| known.get(key))
            .or_else(|| other.and_then(|known| known.get(key)))
    };
    let unknown: Vec<String> = fields
        .keys()
        .filter(|key| rule_of(key.as_str()).is_none())
        .cloned()
        .collect();
    for key in unknown {
        let names = own.into_iter().chain(other).flat_map(|known| known.keys());
        let line_end = rule_of("tail_lines").map(|_| "end_line");
        let spelled = names
            .map(String::as_str)
            .filter(|name| !name.starts_with("args_"))
            .chain(line_end)
            .find(|name| same_name(name, &key));
        // git 도구의 file_path = 저장소 경로로 단정 불가
        let alias = KEY_ALIASES
            .iter()
            .filter(|(from, to)| same_name(from, &key) && rule_of(to).is_some())
            .find(|(_, to)| match *to {
                "path" => !tool_name.starts_with("git-"),
                "force" => rule_of("destination").is_some(),
                _ => true,
            });
        let db_file = tool_name == "run-sqlite-sql"
            && SQLITE_PATH_KEYS.iter().any(|name| same_name(name, &key));
        let target = spelled
            .or(alias.map(|(_, to)| *to))
            .or(db_file.then_some("path"));
        if let Some(target) = target
            && let Some(value) = fields.remove(&key)
        {
            put_once(fields, target, value, &key)?;
        }
    }

    // 3. 선택값: 빈 값 = 미지정, 따옴표째 온 값은 벗김
    fields.retain(|key, value| {
        let Some(choices) = rule_of(key).and_then(|rule| rule["enum"].as_array()) else {
            return true;
        };
        let bare = value
            .as_str()
            .map(|text| json!(text.trim_matches(['"', '\''])));
        if let Some(bare) = bare.filter(|bare| choices.contains(bare)) {
            *value = bare;
        }
        value != ""
    });

    // 4. append, literal 플래그 = mode 값
    for flag in MODE_FLAGS {
        let modes = rule_of("mode").and_then(|rule| rule["enum"].as_array());
        let is_mode = modes.is_some_and(|modes| modes.iter().any(|mode| mode == flag));
        if !is_mode || rule_of(flag).is_some() || !fields.contains_key(flag) {
            continue;
        }
        let Some(wanted) = fields.get(flag).and_then(flag_value) else {
            return Err(format!(
                "{flag} must be true or false; or send mode \"{flag}\""
            ));
        };
        fields.remove(flag);
        let current = fields.get("mode").and_then(Value::as_str);
        let matches_mode = current.is_some_and(|mode| same_name(mode, flag));
        if current.is_some() && matches_mode != wanted {
            return Err(format!(
                "{flag} {wanted} contradicts mode; send only mode \"{flag}\" or another mode"
            ));
        }
        if wanted {
            fields.insert("mode".to_string(), json!(flag));
        }
    }

    // 5. JSON 문자열로 온 배열, 객체와 목록 자리의 값 하나
    for (key, value) in fields.iter_mut() {
        let rule = rule_of(key);
        let kind = match rule {
            Some(rule) => rule["type"].as_str().unwrap_or_default(),
            None if key == "items" || key == "paths" => "array",
            None => "",
        };
        if !matches!(kind, "array" | "object") {
            continue;
        }
        let text = value
            .as_str()
            .filter(|text| text.trim_start().starts_with(['[', '{']))
            // {a,b}/** 는 JSON이 아니라 제외 패턴
            .filter(|text| {
                key != "excludePatterns"
                    || text.trim_start().starts_with('[')
                    || serde_json::from_str::<Value>(text).is_ok()
            });
        if let Some(text) = text {
            let parsed = serde_json::from_str::<Value>(text);
            *value = parsed.map_err(|error| {
                format!("{key} is text that is not valid JSON ({error}); send a real {kind}")
            })?;
        }

        // 목록 자리의 글 하나 = 한 항목 (쉼표나 줄바꿈으로 이은 글은 여럿일 수 있어 거부)
        let is_text_list = rule.map_or(key == "paths", |rule| rule["items"]["type"] == "string");
        let is_lone_text = is_text_list
            && value.as_str().is_some_and(|text| {
                let is_one = !text.contains([',', '\n']);
                let is_brace_glob = key == "excludePatterns" && text.contains('{');
                !text.is_empty() && (is_one || is_brace_glob || key == "queries")
            });
        let is_lone_number = rule.is_some_and(|rule| rule["items"]["type"] == "integer")
            && whole_number(value).is_some();
        if is_lone_text || is_lone_number {
            *value = Value::Array(vec![value.take()]);
        }

        // 평면 argv, 숫자 인자
        let argv_list = rule.is_some_and(|rule| rule["items"]["type"] == "array");
        let Some(argvs) = value.as_array_mut().filter(|_| argv_list) else {
            continue;
        };
        if !argvs.is_empty() && !argvs.iter().any(|argv| argv.is_array() || argv.is_object()) {
            *argvs = vec![Value::Array(std::mem::take(argvs))];
        }
        let words = argvs.iter_mut().filter_map(Value::as_array_mut).flatten();
        for word in words.filter(|word| word.is_number()) {
            *word = Value::String(word.to_string());
        }
    }
    Ok(())
}
fn put_once(fields: &mut Fields, key: &str, value: Value, sent: &str) -> Result<(), String> {
    if fields.get(key).is_some_and(|present| *present != value) {
        return Err(format!(
            "{sent} was sent twice with different values; send one {key}"
        ));
    }
    fields.insert(key.to_string(), value);
    Ok(())
}
// 같은 입력을 가리키는 다른 키에 값이 있으면 빈 키는 미지정
fn drop_blank(fields: &mut Fields, keys: &[&str], rivals: &[&str]) {
    let is_blank = |value: &Value| value == "" || value.as_array().is_some_and(Vec::is_empty);
    let named = rivals
        .iter()
        .filter_map(|key| fields.get(*key))
        .any(|value| !is_blank(value));
    if named {
        fields.retain(|key, value| !keys.contains(&key.as_str()) || !is_blank(value));
    }
}
// 4. Line windows -------------------------------------------------------------
fn settle_line_window(item: &mut Fields) -> Result<(), String> {
    // 1. 끝에서 N줄
    let start = item.get("start_line").map(whole_number);
    if item.contains_key("tail_lines") && item.contains_key("end_line") {
        return Err("tail_lines and end_line were both sent; send only one".to_string());
    }
    if let Some(tail) = item.get("tail_lines").and_then(whole_number) {
        if let Some(Some(start)) = start.filter(|start| *start > Some(1)) {
            return Err(format!(
                "start_line {start} with tail_lines {tail} has two meanings; send {{\"start_line\":{start},\"line_count\":{tail}}} or {{\"tail_lines\":{tail}}}"
            ));
        }
        if start.is_none_or(|start| start == Some(1)) {
            item.remove("start_line");
            item.remove("line_count");
        }
        return Ok(());
    }

    // 2. end_line = line_count로 환산
    let Some(sent_end) = item.remove("end_line") else {
        return Ok(());
    };
    let Some(end) = whole_number(&sent_end) else {
        let found = describe_value(&sent_end);
        return Err(format!(
            "end_line must be a whole number, 1 or more, not {found}"
        ));
    };
    // 잘못된 start_line은 형식 검사가 알림
    let Some(start) = start.unwrap_or(Some(1)) else {
        return Ok(());
    };
    if end < start {
        return Err(format!("end_line {end} is before start_line {start}"));
    }
    let count = end - start + 1;
    let sent = item.get("line_count").map(whole_number);
    if sent.is_some_and(|sent| sent != Some(count)) {
        return Err(format!(
            "end_line {end} and line_count disagree; send only line_count"
        ));
    }
    item.insert("line_count".to_string(), json!(count));
    Ok(())
}
// 5. Payload references -------------------------------------------------------
fn settle_payloads(
    tool_name: &str,
    fields: &mut Fields,
    schema: &Value,
    outer_strays: &[&str],
) -> Result<(), String> {
    let properties = schema["properties"].as_object();
    for path_key in properties.into_iter().flat_map(|known| known.keys()) {
        // 1. 빈 참조 경로 = 미지정
        let is_reference = path_key.ends_with("_path") || path_key.ends_with("Path");
        let is_required = schema["required"]
            .as_array()
            .is_some_and(|keys| keys.iter().any(|key| key == path_key));
        if !is_reference || is_required {
            continue;
        }
        if fields.get(path_key).is_some_and(|path| path == "") {
            fields.remove(path_key);
        }
        let Some(inline_key) = payload_key(path_key, properties) else {
            continue;
        };

        // 2. 본문 한 곳
        if fields.contains_key(path_key) {
            if fields.get(inline_key).is_some_and(|text| text != "") {
                return Err(format!(
                    "{inline_key} and {path_key} were both sent; send only one"
                ));
            }
            fields.remove(inline_key);
            continue;
        }

        // 3. 참조 없는 구간 지정 (length는 자기 계산값이라 버림)
        let snake = path_key.ends_with("_path");
        let (offset_key, length_key) = if snake {
            (
                format!("{inline_key}_offset"),
                format!("{inline_key}_length"),
            )
        } else {
            (format!("{inline_key}Offset"), format!("{inline_key}Length"))
        };
        let offset = fields.remove(&offset_key);
        if offset.is_some_and(|offset| whole_number(&offset) != Some(0)) {
            return Err(format!("{offset_key} works only with {path_key}"));
        }
        let length = fields.remove(&length_key);
        if length.is_some_and(|length| whole_number(&length).is_none()) {
            return Err(format!("{length_key} must be a whole number, 0 or more"));
        }

        // 4. 본문 누락 (빈 값으로 단정하면 텍스트 삭제)
        let optional = matches!(tool_name, "compare-two-files" | "amend-git-commit");
        if !optional && !fields.contains_key(inline_key) {
            let strays: Vec<&str> = fields
                .keys()
                .map(String::as_str)
                .filter(|key| !properties.is_some_and(|known| known.contains_key(*key)))
                .chain(outer_strays.iter().copied())
                .collect();
            let stray = if strays.is_empty() {
                String::new()
            } else {
                format!(" ({tool_name} has no {})", strays.join(", "))
            };
            return Err(format!(
                "{inline_key} is missing{stray}; send {inline_key} or {path_key}, such as {}",
                example_of(schema)
            ));
        }
    }

    // 5. 둘 중 하나만 쓰는 키
    let either = match tool_name {
        "convert-html-to-text" => ["html", "path"],
        "show-git-revision" => ["object", "objects"],
        "compare-two-files" => ["content", "otherPath"],
        _ => return Ok(()),
    };
    drop_blank(fields, &either, &either);
    // compare-two-files는 핸들러가 해당 항목만 거부
    if tool_name != "compare-two-files" && either.iter().all(|key| fields.contains_key(*key)) {
        let [first, second] = either;
        return Err(format!(
            "{first} and {second} were both sent; send only one"
        ));
    }
    if tool_name == "convert-html-to-text" && !either.iter().any(|key| fields.contains_key(*key)) {
        return Err("html is missing; send html or path".to_string());
    }
    Ok(())
}
// 6. Base folder --------------------------------------------------------------
// - 검사를 마친 인자의 상대 경로만 결합, 절대·~·드라이브 경로와 URL 은 그대로
fn join_root(map: &mut Fields) -> Result<(), String> {
    let Some(Value::String(sent)) = map.remove("root") else {
        return Ok(());
    };
    let Some(root) = base_folder(&sent)? else {
        return Ok(());
    };
    let entries = map
        .iter_mut()
        .filter(|(key, _)| matches!(key.as_str(), "paths" | "items"))
        .filter_map(|(_, list)| list.as_array_mut())
        .flatten();
    for entry in entries {
        match entry {
            Value::Object(item) => join_item(root, item),
            path => join_path(root, path),
        }
    }
    Ok(())
}
// 빈 값과 지금 폴더 = 미지정
fn base_folder(sent: &str) -> Result<Option<&str>, String> {
    let root = sent.trim_matches(['"', '\'']);
    if matches!(root, "" | "." | "./" | ".\\") {
        return Ok(None);
    }
    if !is_home(root) && !Path::new(root).has_root() {
        let shown = describe_value(&json!(root));
        return Err(format!(
            "root {shown} is relative; send an absolute folder such as \"C:/repo\""
        ));
    }
    Ok(Some(root))
}
fn is_home(path: &str) -> bool {
    path == "~" || path.starts_with("~/") || path.starts_with("~\\")
}
fn join_item(root: &str, item: &mut Fields) {
    for (key, path) in item.iter_mut() {
        if ROOTED_KEYS.contains(&key.as_str()) {
            join_path(root, path);
        }
    }
}
fn join_path(root: &str, slot: &mut Value) {
    let Some(path) = slot.as_str() else {
        return;
    };
    // 따옴표째 온 절대 경로 포함
    let bare = path.trim_start_matches(['"', '\'']);
    let first = Path::new(bare).components().next();
    let is_anchored = matches!(first, Some(Component::Prefix(_) | Component::RootDir));
    if is_anchored || is_home(bare) || bare.contains("://") {
        return;
    }
    let tail = path
        .strip_prefix("./")
        .or_else(|| path.strip_prefix(".\\"))
        .unwrap_or(path);
    let joined = if matches!(tail, "" | ".") {
        root.to_string()
    } else {
        format!("{}/{tail}", root.trim_end_matches(['/', '\\']))
    };
    *slot = Value::String(joined);
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absorbs_flat_single_item_args() {
        let listed =
            absorb_arg_shape("show-folder-tree", json!({ "path": "C:/x", "depth": 1 })).unwrap();
        assert_eq!(listed["items"][0]["path"], "C:/x");
        assert_eq!(listed["items"][0]["depth"], 1);
        let written = absorb_arg_shape(
            "write-file",
            json!({ "file_path": "C:/x.txt", "content": "a" }),
        )
        .unwrap();
        assert_eq!(written["items"][0]["path"], "C:/x.txt");
        let edited = absorb_arg_shape(
            "replace-text-block",
            json!({ "path": "C:/x.txt", "old_string": "a", "new_string": "b" }),
        )
        .unwrap();
        assert_eq!(edited["items"][0]["file_path"], "C:/x.txt");
        assert!(edited.get("path").is_none());
    }
    #[test]
    fn aliases_item_keys_inside_items() {
        let written = absorb_arg_shape(
            "write-file",
            json!({ "items": [{ "file_path": "C:/y.txt", "content": "b" }] }),
        )
        .unwrap();
        assert_eq!(written["items"][0]["path"], "C:/y.txt");
        let copied = absorb_arg_shape(
            "copy-path",
            json!({ "items": [{ "from": "C:/a", "to": "C:/b" }] }),
        )
        .unwrap();
        assert_eq!(copied["items"][0]["source"], "C:/a");
        assert_eq!(copied["items"][0]["destination"], "C:/b");
    }
    #[test]
    fn promotes_single_read_path_with_range_keys() {
        let ranged = absorb_arg_shape(
            "read-file-lines",
            json!({ "path": "C:/a.txt", "start_line": 3, "line_count": 2 }),
        )
        .unwrap();
        assert_eq!(ranged["items"][0]["path"], "C:/a.txt");
        assert_eq!(ranged["items"][0]["start_line"], 3);
        let read = absorb_arg_shape("read-whole-files", json!({ "path": "C:/a.txt" })).unwrap();
        assert_eq!(read["items"][0]["path"], "C:/a.txt");
    }
    #[test]
    fn normalizes_paths_only_tools() {
        let stat = absorb_arg_shape(
            "get-path-info",
            json!({ "items": [{ "path": "C:/a" }, "C:/b"] }),
        )
        .unwrap();
        assert_eq!(stat["paths"], json!(["C:/a", "C:/b"]));
        let created = absorb_arg_shape("create-folder", json!({ "path": "C:/new" })).unwrap();
        assert_eq!(created["paths"], json!(["C:/new"]));
    }
    #[test]
    fn keeps_tail_lines_and_path_stat_options() {
        let tail = absorb_arg_shape(
            "read-file-lines",
            json!({ "path": "C:/a.log", "tail_lines": 3 }),
        )
        .unwrap();
        assert_eq!(tail["items"][0]["path"], "C:/a.log");
        assert_eq!(tail["items"][0]["tail_lines"], 3);
        assert!(tail.get("tail_lines").is_none());
        let stat = absorb_arg_shape(
            "get-path-info",
            json!({ "path": "C:/a.log", "lines": true, "hash": "sha256" }),
        )
        .unwrap();
        assert_eq!(stat["paths"], json!(["C:/a.log"]));
        assert_eq!(stat["lines"], true);
        assert_eq!(stat["hash"], "sha256");
    }
    #[test]
    fn single_items_object_becomes_array() {
        let shaped = absorb_arg_shape(
            "write-file",
            json!({ "items": { "path": "C:/z.txt", "content": "c" } }),
        )
        .unwrap();
        assert_eq!(shaped["items"][0]["path"], "C:/z.txt");
    }
    #[test]
    fn leaves_proper_batch_args_untouched() {
        let args =
            json!({ "items": [{ "path": "C:/a" }, { "path": "C:/b" }], "allowMissing": true });
        let shaped = absorb_arg_shape("show-folder-tree", args.clone()).unwrap();
        assert_eq!(shaped, args);
    }
    #[test]
    fn path_remove_accepts_simple_paths_array() {
        // get-path-info/create-folder 처럼 단순 paths 배열을 받아 items 로 승격하고 공유 플래그를 접어 넣는다.
        let shaped = absorb_arg_shape(
            "delete-path-permanently",
            json!({ "paths": ["C:/a", "C:/b"], "recursive": true }),
        )
        .unwrap();
        assert_eq!(shaped["items"][0]["path"], "C:/a");
        assert_eq!(shaped["items"][1]["path"], "C:/b");
        assert_eq!(shaped["items"][0]["recursive"], true);
        assert_eq!(shaped["items"][1]["recursive"], true);
        assert!(shaped.get("paths").is_none());
        assert!(shaped.get("recursive").is_none());
    }
    #[test]
    fn coerces_json_string_encoded_arrays() {
        // 에이전트가 배열을 JSON 문자열로 보내도(스키마 오용 실패 재현) 파싱해 정상 shape 로 흡수한다.
        let removed = absorb_arg_shape(
            "delete-path-permanently",
            json!({ "paths": "[\"C:/a\", \"C:/b\"]" }),
        )
        .unwrap();
        assert_eq!(removed["items"][0]["path"], "C:/a");
        assert_eq!(removed["items"][1]["path"], "C:/b");
        let stat = absorb_arg_shape("get-path-info", json!({ "paths": "[\"C:/x\"]" })).unwrap();
        assert_eq!(stat["paths"][0], "C:/x");
    }
    #[test]
    fn wraps_flat_calls_for_integrated_tools() {
        let replaced = absorb_arg_shape(
            "replace-pattern-in-files",
            json!({ "path": "C:/a.rs", "pattern": "a", "replacement": "b", "expected_replacements": 2 }),
        ).unwrap();
        assert_eq!(replaced["items"][0]["file_path"], "C:/a.rs");
        assert_eq!(replaced["items"][0]["expectedReplacements"], 2);
        let found = absorb_arg_shape(
            "find-paths-by-attributes",
            json!({ "path": "C:/r", "glob": "*.rs" }),
        )
        .unwrap();
        assert_eq!(found["items"][0]["glob"], "*.rs");
        let diffed = absorb_arg_shape(
            "compare-two-files",
            json!({ "file_path": "C:/a", "other_path": "C:/b" }),
        )
        .unwrap();
        assert_eq!(diffed["items"][0]["path"], "C:/a");
        assert_eq!(diffed["items"][0]["otherPath"], "C:/b");
        let previewed = absorb_arg_shape(
            "replace-text-block",
            json!({ "path": "C:/x", "old_string": "a", "new_string": "b", "dryRun": true }),
        )
        .unwrap();
        assert_eq!(previewed["items"][0]["dryRun"], true);
        let snake = absorb_arg_shape(
            "edit-lines-by-number",
            json!({ "items": [{ "file_path": "C:/x", "start_line": 1, "replacement": "a", "dry_run": true }] }),
        )
        .unwrap();
        assert_eq!(snake["items"][0]["dryRun"], true);
        assert!(snake["items"][0].get("dry_run").is_none());
    }
    #[test]
    fn a_lone_pattern_or_number_becomes_a_list() {
        for tool in ["find-paths-by-attributes", "search-file-contents"] {
            let sent = json!({ "path": "C:/a", "pattern": "x", "excludePatterns": "*.{js,ts}" });
            let shaped = absorb_arg_shape(tool, sent).unwrap();
            assert_eq!(
                shaped["items"][0]["excludePatterns"],
                json!(["*.{js,ts}"]),
                "{tool}"
            );
            let sent = json!({ "path": "C:/a", "pattern": "x", "excludePatterns": "{a,b}/**" });
            let shaped = absorb_arg_shape(tool, sent).unwrap();
            assert_eq!(
                shaped["items"][0]["excludePatterns"],
                json!(["{a,b}/**"]),
                "{tool}"
            );
            let joined =
                json!({ "path": "C:/a", "pattern": "x", "excludePatterns": "dist,target" });
            let refused = absorb_arg_shape(tool, joined).unwrap_err();
            assert!(
                refused.contains("excludePatterns must be an array"),
                "{refused}"
            );
        }
        if cfg!(windows) {
            let shaped = absorb_arg_shape("list-processes", json!({ "pids": "4" })).unwrap();
            assert_eq!(shaped["pids"], json!([4]));
            let refused = absorb_arg_shape("list-processes", json!({ "pids": "x" })).unwrap_err();
            assert!(refused.contains("such as [1]"), "{refused}");
        }
    }
    #[test]
    fn end_line_is_read_in_any_spelling_and_named_when_wrong() {
        let window = |extra: Value| {
            let mut sent = json!({ "path": "C:/a.txt" });
            sent.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            absorb_arg_shape("read-file-lines", sent)
        };
        let shaped = window(json!({ "startLine": 3, "endLine": 5 })).unwrap();
        assert_eq!(shaped["items"][0]["start_line"], 3);
        assert_eq!(shaped["items"][0]["line_count"], 3);
        for (extra, reason) in [
            (json!({ "end_line": -1 }), "end_line must be a whole number"),
            (
                json!({ "start_line": -2, "end_line": 5 }),
                "start_line must be a whole number",
            ),
            (
                json!({ "tail_lines": 5, "end_line": 9 }),
                "tail_lines and end_line were both sent",
            ),
            (json!({ "zzz": 1 }), "accepted: allowMissing, end_line"),
        ] {
            let refused = window(extra).unwrap_err();
            assert!(refused.contains(reason), "{refused}");
        }
    }
    #[test]
    fn a_missing_body_names_the_keys_sent_instead() {
        let sent = json!({ "path": "C:/a.txt", "old_text": "a", "new_text": "b" });
        let refused = absorb_arg_shape("replace-text-block", sent).unwrap_err();
        assert!(
            refused.contains("(replace-text-block has no new_text, old_text)"),
            "{refused}"
        );
        let plain = absorb_arg_shape("write-file", json!({ "path": "C:/a.txt" })).unwrap_err();
        assert!(plain.contains("content is missing; send"), "{plain}");
    }
    #[test]
    fn refuses_broken_json_paths() {
        // [ 로 시작하는 깨진 JSON은 경로 하나로 추측하지 않고 오류를 낸다.
        let broken =
            absorb_arg_shape("get-path-info", json!({ "paths": "[\"C:/a\"" })).unwrap_err();
        assert!(broken.contains("not valid JSON"), "{broken}");
    }
    #[test]
    fn promotes_stringified_scalars_by_schema_type() {
        // 1. 불리언, 숫자
        let found = absorb_arg_shape(
            "find-paths-by-attributes",
            json!({ "items": [{ "path": "C:/a", "lines": "true", "maxResults": "10", "timeout_ms": 1500.5 }] }),
        )
        .unwrap();
        let item = &found["items"][0];
        assert_eq!(item["lines"], true);
        assert_eq!(item["maxResults"], 10);
        assert_eq!(item["timeout_ms"], 1501);

        // 2. 숫자처럼 보이는 글자는 그대로
        let shown = absorb_arg_shape(
            "show-git-revision",
            json!({ "path": "C:/r", "object": "123456" }),
        );
        assert_eq!(shown.unwrap()["object"], "123456");
        for (key, value) in [("maxResults", "10x"), ("lines", "yes")] {
            let args = json!({ "path": "C:/a", key: value });
            let refused = absorb_arg_shape("find-paths-by-attributes", args).unwrap_err();
            assert!(
                refused.contains(key) && refused.contains(value),
                "{refused}"
            );
        }
    }
    #[test]
    fn keeps_redis_argv_shapes() {
        let flat = json!({ "commands": ["LRANGE", "list", 0, -1] });
        let expected = json!([["LRANGE", "list", "0", "-1"]]);
        let shaped = absorb_arg_shape("run-redis-command", flat).unwrap();
        assert_eq!(shaped["commands"], expected);
        let text = json!({ "commands": "[[\"LRANGE\",\"list\",0,-1]]" });
        let shaped = absorb_arg_shape("run-redis-command", text).unwrap();
        assert_eq!(shaped["commands"], expected);
    }
    #[test]
    fn options_beside_items_reach_every_item() {
        let args = json!({ "items": ["C:/a", { "path": "C:/b" }], "recursive": "true" });
        let shaped = absorb_arg_shape("delete-path-permanently", args).unwrap();
        let flags: Vec<&Value> = (0..2).map(|at| &shaped["items"][at]["recursive"]).collect();
        assert_eq!(flags, [true, true]);
        assert!(shaped.get("recursive").is_none());
        let args = json!({ "paths": ["C:/a"], "items": [{ "path": "C:/b", "force": false }], "force": true });
        let refused = absorb_arg_shape("delete-path-permanently", args).unwrap_err();
        assert!(refused.contains("items[1].force differs"), "{refused}");
    }
    #[test]
    fn flat_path_move_keeps_force() {
        let flags = [
            ("force", json!(true)),
            ("force", json!("true")),
            ("overwrite", json!(true)),
        ];
        for (key, flag) in flags {
            let args = json!({ "source": "C:/a", "destination": "C:/b", key: flag });
            let shaped = absorb_arg_shape("move-path", args).unwrap();
            let expected = json!([{ "source": "C:/a", "destination": "C:/b", "force": true }]);
            assert_eq!(shaped, json!({ "items": expected }), "{key}");
        }
    }
    #[test]
    fn refuses_calls_with_two_readings() {
        let calls = [
            (
                "find-paths-by-attributes",
                json!({ "path": "C:/a", "maxDepth": 1, "max_depth": 2 }),
                "maxDepth",
            ),
            (
                "copy-path",
                json!({ "from": "a", "source": "b", "to": "c" }),
                "source",
            ),
            (
                "delete-path-permanently",
                json!({ "path": "C:/a", "overwrite": true }),
                "overwrite",
            ),
            (
                "write-file",
                json!({ "paths": ["C:/a", "C:/b"], "content": "x" }),
                "paths",
            ),
            (
                "show-git-diff",
                json!({ "path": "C:/r", "file_path": "a.rs" }),
                "file_path",
            ),
            (
                "convert-html-to-text",
                json!({ "html": "<p>", "path": "C:/a.html" }),
                "only one",
            ),
            (
                "read-file-lines",
                json!({ "path": "C:/a", "start_line": 9, "end_line": 3 }),
                "end_line",
            ),
        ];
        for (tool, args, hint) in calls {
            let refused = absorb_arg_shape(tool, args).unwrap_err();
            assert!(refused.contains(hint), "{tool}: {refused}");
        }
    }
    #[test]
    fn blank_targets_beside_a_real_one_are_not_given() {
        let item = json!([{ "path": "C:/a" }]);
        let page = json!([{ "url": "https://a.test" }]);
        // (도구, 호출, 정리된 호출)
        let calls = [
            (
                "read-whole-files",
                json!({ "paths": [], "items": item }),
                json!({ "items": item }),
            ),
            (
                "read-whole-files",
                json!({ "paths": ["C:/a"], "items": [] }),
                json!({ "paths": ["C:/a"] }),
            ),
            (
                "read-whole-files",
                json!({ "path": "C:/a", "paths": "[]", "items": "" }),
                json!({ "items": item }),
            ),
            (
                "read-whole-files",
                json!({ "path": "", "items": item }),
                json!({ "items": item }),
            ),
            (
                "read-file-lines",
                json!({ "paths": [], "items": item }),
                json!({ "items": item }),
            ),
            (
                "get-path-info",
                json!({ "paths": ["C:/a"], "items": [] }),
                json!({ "paths": ["C:/a"] }),
            ),
            (
                "get-path-info",
                json!({ "paths": [], "items": item }),
                json!({ "paths": ["C:/a"] }),
            ),
            (
                "delete-path-permanently",
                json!({ "paths": [], "items": item }),
                json!({ "items": item }),
            ),
            (
                "delete-path-permanently",
                json!({ "paths": ["C:/a"], "items": [] }),
                json!({ "items": item }),
            ),
            (
                "fetch-page-text",
                json!({ "url": "https://a.test", "items": [] }),
                json!({ "url": "https://a.test" }),
            ),
            (
                "fetch-page-text",
                json!({ "url": "", "items": page }),
                json!({ "items": page }),
            ),
            (
                "search-web",
                json!({ "query": "x", "queries": [], "items": [] }),
                json!({ "query": "x" }),
            ),
            (
                "search-web",
                json!({ "query": "", "queries": ["x"], "items": [] }),
                json!({ "queries": ["x"] }),
            ),
            (
                "convert-html-to-text",
                json!({ "path": "C:/a", "html": "" }),
                json!({ "items": item }),
            ),
            (
                "convert-html-to-text",
                json!({ "items": [{ "html": "<p>", "path": "" }] }),
                json!({ "items": [{ "html": "<p>" }] }),
            ),
            (
                "show-git-revision",
                json!({ "path": "C:/r", "object": "HEAD", "objects": [] }),
                json!({ "path": "C:/r", "object": "HEAD" }),
            ),
            (
                "show-git-revision",
                json!({ "path": "C:/r", "object": "", "objects": ["HEAD"] }),
                json!({ "path": "C:/r", "objects": ["HEAD"] }),
            ),
            (
                "compare-two-files",
                json!({ "path": "C:/a", "otherPath": "C:/b", "content": "" }),
                json!({ "items": [{ "path": "C:/a", "otherPath": "C:/b" }] }),
            ),
        ];
        for (tool, call, expected) in calls {
            let shaped = absorb_arg_shape(tool, call.clone());
            assert_eq!(shaped, Ok(expected), "{tool} {call}");
        }
    }
    #[test]
    fn blank_targets_alone_are_still_refused() {
        let calls = [
            ("read-whole-files", json!({ "paths": [] }), "paths is empty"),
            (
                "read-whole-files",
                json!({ "paths": [], "items": [] }),
                "paths is empty",
            ),
            (
                "delete-path-permanently",
                json!({ "paths": [], "items": [], "recursive": true }),
                "paths is empty",
            ),
            (
                "delete-path-permanently",
                json!({ "path": "", "items": [], "recursive": true }),
                "items is empty",
            ),
            (
                "find-paths-by-attributes",
                json!({ "path": "", "glob": "*" }),
                "path is empty",
            ),
            (
                "download-url-to-file",
                json!({ "url": "https://a.test", "path": "", "items": [] }),
                "path is empty",
            ),
            ("fetch-page-text", json!({ "items": [] }), "items is empty"),
            (
                "show-git-revision",
                json!({ "path": "C:/r", "objects": [] }),
                "objects is empty",
            ),
            (
                "write-file",
                json!({ "path": "C:/a", "items": [] }),
                "content is missing",
            ),
        ];
        for (tool, call, hint) in calls {
            let refused = absorb_arg_shape(tool, call.clone()).unwrap_err();
            assert!(refused.contains(hint), "{tool} {call}: {refused}");
        }
    }
    #[test]
    fn empty_text_and_empty_choices_keep_their_meaning() {
        // 1. 빈 본문은 값
        let bodies = [
            ("write-file", json!([{ "path": "C:/a", "content": "" }])),
            (
                "replace-text-block",
                json!([{ "file_path": "C:/a", "old_string": "x", "new_string": "" }]),
            ),
            (
                "edit-lines-by-number",
                json!([{ "file_path": "C:/a", "start_line": 1, "replacement": "" }]),
            ),
            (
                "replace-pattern-in-files",
                json!([{ "file_path": "C:/a", "pattern": "x", "replacement": "" }]),
            ),
            (
                "compare-two-files",
                json!([{ "path": "C:/a", "content": "" }]),
            ),
            ("convert-html-to-text", json!([{ "html": "" }])),
        ];
        for (tool, items) in bodies {
            let shaped = absorb_arg_shape(tool, json!({ "items": items, "paths": [] }));
            assert_eq!(shaped, Ok(json!({ "items": items })), "{tool}");
        }

        // 2. 빈 선택값은 미지정
        let args = json!({ "path": "C:/a", "content": "x", "mode": "", "append": true });
        let written = absorb_arg_shape("write-file", args).unwrap();
        assert_eq!(written["items"][0]["mode"], "append");
        let args = json!({ "path": "C:/r", "object": "HEAD", "format": "" });
        let shown = absorb_arg_shape("show-git-revision", args).unwrap();
        assert_eq!(shown, json!({ "path": "C:/r", "object": "HEAD" }));
        let args = json!({ "items": [{ "url": "https://a.test", "dump": "" }], "dump": "" });
        let fetched = absorb_arg_shape("fetch-page-text", args).unwrap();
        assert_eq!(fetched, json!({ "items": [{ "url": "https://a.test" }] }));
    }
    #[test]
    fn unwraps_one_item_for_single_call_tools() {
        let args = json!({ "items": [{ "path": "C:/a.db", "sql": "SELECT 1", "sql_path": "" }] });
        let shaped = absorb_arg_shape("run-sqlite-sql", args).unwrap();
        assert_eq!(shaped, json!({ "path": "C:/a.db", "sql": "SELECT 1" }));
        let args = json!({ "items": [{ "name": "a" }, { "name": "b" }] });
        assert!(absorb_arg_shape("list-processes", args).is_err());
    }
}

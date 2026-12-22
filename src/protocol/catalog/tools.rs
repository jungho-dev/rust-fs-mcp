//! tools.rs
//! protocol::catalog::tools
//!
//! Single source of truth for the public tool catalog (name, title, annotation, JSON input schema) exposed by tools/list.
//! Caches the fixed full catalog in OnceLock.
//! Marks the fixed always-load tool set with _meta {"anthropic/alwaysLoad": true} so
//! schema-deferring hosts expose those tools upfront.
//! Declares _meta {"anthropic/maxResultSizeChars"} from the server output budget so the host
//! keeps results inline instead of saving them to a file.
//!

use crate::core::client::ClientHost;
use crate::core::response::host_output_bytes;
use crate::core::settings::settings;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;

static FULL_TOOL_CATALOG: OnceLock<Vec<Value>> = OnceLock::new();
static WIRE_TOOLS_JSON: OnceLock<String> = OnceLock::new();
// Claude Code 허용 상한
const MAX_RESULT_SIZE_CHARS: usize = 500_000;
const ALWAYS_LOAD: &[&str] = &[
    "file-read",
    "fs-search",
    "path-find",
    "file-edit-lines",
    "file-edit",
    "git-status",
    "git-diff",
    "dir-list",
    "file-read-line-range",
    "path-stat",
    "git-show",
    "file-write",
    "dir-create",
    "path-copy",
    "path-remove",
    "file-diff",
    "web-search",
    "web-fetch",
    "web-extract",
    "download-to-file",
    "proc-list",
];

// 1. Tool catalog -------------------------------------------------------------
pub fn tool_catalog() -> Vec<Value> {
    full_tool_catalog_ref().clone()
}
// The tools/list wire body `{"tools":[...]}` is serialized exactly once per process and the
// server splices the cached bytes into the response envelope verbatim — zero re-serialization
// (and zero catalog clone) on the warm path, mirroring go-fs-mcp WireTools.
pub fn wire_tools_json() -> &'static str {
    WIRE_TOOLS_JSON.get_or_init(|| {
        let mut out = String::with_capacity(32 * 1024);
        out.push_str("{\"tools\":");
        match serde_json::to_string(full_tool_catalog_ref()) {
            Ok(tools) => out.push_str(&tools),
            Err(_) => out.push_str("[]"),
        }
        out.push('}');
        out
    })
}
fn full_tool_catalog_ref() -> &'static Vec<Value> {
    FULL_TOOL_CATALOG.get_or_init(|| {
        build_tool_catalog(settings().mysql.is_some(), !settings().redis.is_empty())
    })
}
// mysql-query는 [mysql], redis-command는 [redis] 설정 시에만 노출
fn build_tool_catalog(with_mysql: bool, with_redis: bool) -> Vec<Value> {
    let mut tools = vec![
        tool(
            "file-read",
            "Read Files",
            read_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "file-read-line-range",
            "Read Line Ranges",
            line_range_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "file-write",
            "Write Files",
            write_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "dir-create",
            "Create Directories",
            dir_create_schema(),
            false,
            Some(false),
            Some(false),
        ),
        tool(
            "dir-list",
            "List Directories",
            dir_list_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "path-copy",
            "Copy Paths",
            copy_schema(),
            false,
            Some(false),
            Some(false),
        ),
        tool(
            "path-move",
            "Move Paths",
            move_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "path-remove",
            "Remove Paths",
            remove_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "fs-search",
            "Search File Contents",
            search_regex_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "path-find",
            "Find Paths",
            path_find_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "path-stat",
            "Path Metadata",
            infos_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "file-edit",
            "Replace Text Blocks",
            edit_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "file-edit-lines",
            "Edit File Lines",
            edit_lines_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "file-replace",
            "Replace by Pattern",
            replace_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "file-diff",
            "Compare Files",
            file_diff_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "git-add",
            "Stage Git Files",
            git_add_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "git-amend",
            "Amend Git Commit",
            git_amend_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "git-commit",
            "Create Git Commit",
            git_commit_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "git-diff",
            "Show Git Diff",
            git_diff_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "git-show",
            "Show Git Objects",
            git_show_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "git-status",
            "Show Git Status",
            git_status_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "web-search",
            "Search the Web",
            web_search_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "web-fetch",
            "Fetch URLs",
            web_fetch_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "web-extract",
            "Extract HTML Content",
            web_extract_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "download-to-file",
            "Download Files",
            download_schema(),
            false,
            Some(true),
            Some(true),
        ),
    ];
    if cfg!(windows) {
        tools.push(tool(
            "proc-list",
            "List Processes",
            proc_list_schema(),
            true,
            None,
            Some(false),
        ));
    }
    tools.push(tool(
        "sqlite-query",
        "Run SQLite SQL",
        sqlite_query_schema(),
        false,
        Some(true),
        Some(false),
    ));
    if with_mysql {
        tools.push(tool(
            "mysql-query",
            "Query MySQL",
            mysql_query_schema(),
            true,
            None,
            Some(false),
        ));
    }
    if with_redis {
        tools.push(tool(
            "redis-command",
            "Run Redis Commands",
            redis_command_schema(),
            false,
            Some(true),
            Some(false),
        ));
    }
    // 서버 예산 = 클라이언트 상한 (파일 덤프 방지)
    let result_chars = host_output_bytes(ClientHost::ClaudeCode).min(MAX_RESULT_SIZE_CHARS);
    for tool in tools.iter_mut() {
        let name = tool["name"].as_str().unwrap_or("");
        let mut meta = Map::new();
        if ALWAYS_LOAD.contains(&name) {
            meta.insert("anthropic/alwaysLoad".to_string(), json!(true));
        }
        meta.insert(
            "anthropic/maxResultSizeChars".to_string(),
            json!(result_chars),
        );
        tool["_meta"] = Value::Object(meta);
    }
    tools
}
// 2. Tool entry ---------------------------------------------------------------
fn tool(
    name: &str,
    title: &str,
    input_schema: Value,
    read_only: bool,
    destructive: Option<bool>,
    open_world: Option<bool>,
) -> Value {
    let mut annotations = Map::new();
    annotations.insert("title".to_string(), json!(title));
    annotations.insert("readOnlyHint".to_string(), json!(read_only));
    if let Some(value) = destructive {
        annotations.insert("destructiveHint".to_string(), json!(value));
    }
    if let Some(value) = open_world {
        annotations.insert("openWorldHint".to_string(), json!(value));
    }
    json!({
      "name": name,
      "title": title,
      "inputSchema": input_schema,
      "annotations": annotations
    })
}
// 3. Schema helpers -----------------------------------------------------------
fn object_schema(properties: Map<String, Value>, required: Vec<&str>) -> Value {
    let mut props = properties;
    props.insert("args_path".to_string(), string());
    props.insert("args_offset".to_string(), number_default(0));
    props.insert("args_length".to_string(), number());
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    schema.insert("additionalProperties".to_string(), json!(false));
    Value::Object(schema)
}
fn item_object(properties: Map<String, Value>, required: Vec<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    schema.insert("additionalProperties".to_string(), json!(false));
    Value::Object(schema)
}
fn array_of(item: Value) -> Value {
    json!({"type": "array", "items": item, "minItems": 1})
}
fn prop(entries: Vec<(&str, Value)>) -> Map<String, Value> {
    entries
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}
fn string() -> Value {
    json!({"type": "string"})
}
fn number() -> Value {
    json!({"type": "number"})
}
fn integer_min(value: i64) -> Value {
    json!({"type": "integer", "minimum": value})
}
fn boolean() -> Value {
    json!({"type": "boolean"})
}
fn boolean_default(value: bool) -> Value {
    json!({"type": "boolean", "default": value})
}
fn number_default(value: i64) -> Value {
    json!({"type": "number", "default": value})
}
fn string_array() -> Value {
    json!({"type": "array", "items": {"type": "string"}})
}
fn string_array_min() -> Value {
    json!({"type": "array", "items": {"type": "string"}, "minItems": 1})
}
fn enum_str(values: &[&str], default: Option<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("string"));
    schema.insert("enum".to_string(), json!(values));
    if let Some(default) = default {
        schema.insert("default".to_string(), json!(default));
    }
    Value::Object(schema)
}
// 4. Public schemas -----------------------------------------------------------
fn read_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("isUrl", boolean_default(false)),
            ("offset", number_default(0)),
            ("length", number()),
            ("pages", string()),
        ]),
        vec!["path"],
    )
}
fn read_schema() -> Value {
    object_schema(
        prop(vec![
            ("allowMissing", boolean_default(false)),
            ("paths", string_array_min()),
            ("items", array_of(read_item_schema())),
        ]),
        vec![],
    )
}
fn line_range_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            (
                "start_line",
                json!({"type": "integer", "minimum": 1, "default": 1}),
            ),
            ("line_count", integer_min(1)),
            ("tail_lines", integer_min(1)),
        ]),
        vec!["path"],
    )
}
fn line_range_schema() -> Value {
    object_schema(
        prop(vec![
            ("allowMissing", boolean_default(false)),
            ("paths", string_array_min()),
            ("items", array_of(line_range_item_schema())),
        ]),
        vec![],
    )
}
fn write_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("content_path", string()),
            ("content", string()),
            ("content_offset", number_default(0)),
            ("content_length", number()),
            ("mode", enum_str(&["rewrite", "append"], Some("rewrite"))),
        ]),
        vec!["path"],
    )
}
fn write_schema() -> Value {
    object_schema(
        prop(vec![("items", array_of(write_item_schema()))]),
        vec!["items"],
    )
}
fn dir_create_schema() -> Value {
    object_schema(prop(vec![("paths", string_array_min())]), vec!["paths"])
}
fn dir_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("depth", number_default(2)),
            ("maxEntries", integer_min(1)),
            (
                "excludePatterns",
                json!({"type": "array", "items": {"type": "string"}, "default": []}),
            ),
            ("includeFiles", boolean_default(true)),
            ("noDefaultExcludes", boolean_default(false)),
        ]),
        vec!["path"],
    )
}
fn dir_list_schema() -> Value {
    object_schema(
        prop(vec![
            ("allowMissing", boolean_default(false)),
            ("items", array_of(dir_item_schema())),
        ]),
        vec!["items"],
    )
}
fn copy_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("source", string()),
                    ("destination", string()),
                    ("recursive", boolean_default(false)),
                    ("force", boolean_default(false)),
                ]),
                vec!["source", "destination"],
            )),
        )]),
        vec!["items"],
    )
}
fn move_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![("source", string()), ("destination", string())]),
                vec!["source", "destination"],
            )),
        )]),
        vec!["items"],
    )
}
fn remove_schema() -> Value {
    // paths[](간단 삭제) 또는 items[](항목별 플래그) 중 하나를 받는다(둘 다 선택, 핸들러가 존재 검증).
    object_schema(
        prop(vec![
            ("paths", string_array_min()),
            ("recursive", boolean_default(false)),
            ("force", boolean_default(false)),
            (
                "items",
                array_of(item_object(
                    prop(vec![
                        ("path", string()),
                        ("recursive", boolean_default(false)),
                        ("force", boolean_default(false)),
                    ]),
                    vec!["path"],
                )),
            ),
        ]),
        vec![],
    )
}
fn search_regex_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("pattern", string()),
            ("pattern_path", string()),
            ("pattern_offset", number_default(0)),
            ("pattern_length", number()),
            ("filePattern", string()),
            ("ignoreCase", boolean()),
            ("respectGitignore", boolean_default(true)),
            (
                "maxColumns",
                json!({"type": "integer", "minimum": 0, "default": 500}),
            ),
            ("encoding", string()),
            ("literal", boolean_default(false)),
            ("wordMatch", boolean_default(false)),
            ("multiline", boolean_default(false)),
            ("maxResults", number()),
            ("includeHidden", boolean_default(false)),
            ("noDefaultExcludes", boolean_default(false)),
            ("contextLines", number_default(2)),
            ("timeout_ms", number_default(25000)),
        ]),
        vec!["path"],
    )
}
fn search_regex_schema() -> Value {
    object_schema(
        prop(vec![("items", array_of(search_regex_item_schema()))]),
        vec!["items"],
    )
}
fn infos_schema() -> Value {
    object_schema(
        prop(vec![
            ("allowMissing", boolean_default(false)),
            ("paths", string_array_min()),
            ("lines", boolean_default(false)),
            ("hash", enum_str(&["sha256"], None)),
        ]),
        vec!["paths"],
    )
}
fn proc_list_schema() -> Value {
    object_schema(
        prop(vec![
            ("name", string()),
            (
                "pids",
                json!({"type": "array", "items": {"type": "integer", "minimum": 0}}),
            ),
            (
                "maxResults",
                json!({"type": "integer", "minimum": 1, "maximum": 2000, "default": 200}),
            ),
        ]),
        vec![],
    )
}
fn edit_lines_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("file_path", string()),
                    ("start_line", integer_min(1)),
                    ("end_line", integer_min(1)),
                    ("replacement", string()),
                    ("replacement_path", string()),
                    ("replacement_offset", number_default(0)),
                    ("replacement_length", number()),
                    ("after", boolean_default(false)),
                    ("expected_lines", number()),
                    ("dryRun", boolean_default(false)),
                ]),
                vec!["file_path", "start_line"],
            )),
        )]),
        vec!["items"],
    )
}
fn edit_schema() -> Value {
    let expected = json!({"type": "integer", "minimum": 1, "default": 1});
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("file_path", string()),
                    ("old_string", string()),
                    ("old_string_path", string()),
                    ("old_string_offset", number_default(0)),
                    ("old_string_length", number()),
                    ("new_string", string()),
                    ("new_string_path", string()),
                    ("new_string_offset", number_default(0)),
                    ("new_string_length", number()),
                    ("expected_replacements", expected),
                    ("replace_all", boolean_default(false)),
                    ("dryRun", boolean_default(false)),
                ]),
                vec!["file_path"],
            )),
        )]),
        vec!["items"],
    )
}
fn replace_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("file_path", string()),
                    ("pattern", string()),
                    ("pattern_path", string()),
                    ("pattern_offset", number_default(0)),
                    ("pattern_length", number()),
                    ("replacement", string()),
                    ("replacement_path", string()),
                    ("replacement_offset", number_default(0)),
                    ("replacement_length", number()),
                    (
                        "mode",
                        enum_str(&["regex", "literal", "ast"], Some("regex")),
                    ),
                    ("ignoreCase", boolean_default(false)),
                    ("dotAll", boolean_default(false)),
                    ("wordMatch", boolean_default(false)),
                    (
                        "maxReplacements",
                        json!({"type": "integer", "minimum": 0, "default": 0}),
                    ),
                    ("expectedReplacements", integer_min(0)),
                    ("lang", string()),
                    ("timeout_ms", number_default(25000)),
                    ("dryRun", boolean_default(false)),
                ]),
                vec!["file_path"],
            )),
        )]),
        vec!["items"],
    )
}
fn file_diff_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("path", string()),
                    ("otherPath", string()),
                    ("content", string()),
                    ("content_path", string()),
                    ("content_offset", number_default(0)),
                    ("content_length", number()),
                    (
                        "contextLines",
                        json!({"type": "integer", "minimum": 0, "maximum": 10000, "default": 3}),
                    ),
                    ("ignoreWhitespace", boolean_default(false)),
                    (
                        "algorithm",
                        enum_str(&["myers", "patience", "histogram"], Some("myers")),
                    ),
                ]),
                vec!["path"],
            )),
        )]),
        vec!["items"],
    )
}
fn path_find_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("path", string()),
                    ("pattern", string()),
                    ("glob", string()),
                    ("fullPath", boolean_default(false)),
                    ("ignoreCase", boolean()),
                    (
                        "type",
                        enum_str(&["any", "file", "directory", "symlink"], Some("any")),
                    ),
                    ("extension", string()),
                    ("size", string()),
                    ("changedWithin", string()),
                    ("changedBefore", string()),
                    ("empty", boolean_default(false)),
                    ("minDepth", integer_min(0)),
                    ("maxDepth", integer_min(0)),
                    ("includeHidden", boolean_default(false)),
                    ("respectGitignore", boolean_default(true)),
                    ("noDefaultExcludes", boolean_default(false)),
                    (
                        "excludePatterns",
                        json!({"type": "array", "items": {"type": "string"}, "default": []}),
                    ),
                    ("followLinks", boolean_default(false)),
                    (
                        "sortBy",
                        enum_str(&["path", "modified", "size", "lines"], Some("path")),
                    ),
                    ("lines", boolean_default(false)),
                    ("details", boolean_default(false)),
                    ("maxResults", integer_min(1)),
                    ("timeout_ms", number_default(25000)),
                ]),
                vec!["path"],
            )),
        )]),
        vec!["items"],
    )
}
fn git_add_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("paths", string_array()),
            ("all", boolean()),
            ("update", boolean()),
            ("force", boolean()),
        ]),
        vec!["path"],
    )
}
fn git_amend_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("message", string()),
            ("messagePath", string()),
            ("messageOffset", number_default(0)),
            ("messageLength", number()),
            (
                "author",
                item_object(
                    prop(vec![
                        ("name", json!({"type": "string", "minLength": 1})),
                        ("email", json!({"type": "string", "format": "email"})),
                    ]),
                    vec!["name", "email"],
                ),
            ),
            ("resetAuthor", boolean()),
            ("allowEmpty", boolean()),
            ("noVerify", boolean()),
            ("filesToStage", string_array()),
        ]),
        vec!["path"],
    )
}
fn git_commit_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("message", string()),
            ("messagePath", string()),
            ("messageOffset", number_default(0)),
            ("messageLength", number()),
            (
                "author",
                item_object(
                    prop(vec![
                        ("name", json!({"type": "string", "minLength": 1})),
                        ("email", json!({"type": "string", "format": "email"})),
                    ]),
                    vec!["name", "email"],
                ),
            ),
            ("amend", boolean()),
            ("allowEmpty", boolean()),
            ("noVerify", boolean()),
            ("filesToStage", string_array()),
        ]),
        vec!["path"],
    )
}
fn git_diff_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("target", string()),
            ("source", string()),
            ("paths", string_array()),
            ("staged", boolean()),
            ("nameOnly", boolean()),
            ("stat", boolean()),
            ("check", boolean()),
            ("contextLines", integer_min(0)),
        ]),
        vec!["path"],
    )
}
fn git_show_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("object", string()),
            ("objects", string_array_min()),
            ("filePath", string()),
            ("format", json!({"type": "string", "enum": ["raw"]})),
            ("stat", boolean()),
        ]),
        vec!["path"],
    )
}
fn git_status_schema() -> Value {
    object_schema(
        prop(vec![("path", string()), ("includeUntracked", boolean())]),
        vec!["path"],
    )
}
fn web_dump_values() -> [&'static str; 5] {
    ["html", "text", "markdown", "links", "readability"]
}
fn web_search_schema() -> Value {
    let query = string();
    let max_results = json!({"type": "integer", "minimum": 1, "maximum": 20, "default": 10});
    let page = json!({
        "type": "integer",
        "minimum": 1,
        "maximum": 10,
        "default": 1,
        "description": "Result page (1-10, Bing pagination only)"
    });
    let engine = json!({
        "type": "string",
        "enum": ["auto", "bing", "duckduckgo", "ddg", "google"],
        "default": "auto",
        "description": "auto prefers Bing, then falls back to other engines"
    });
    let fetch_top = json!({"type": "integer", "minimum": 0, "maximum": 5, "default": 0});
    let fetch_chars = json!({"type": "integer", "minimum": 1, "default": 3000});
    let lang = string();
    object_schema(
        prop(vec![
            ("query", query.clone()),
            ("queries", array_of(string())),
            (
                "items",
                array_of(item_object(
                    prop(vec![
                        ("query", query),
                        ("maxResults", max_results.clone()),
                        ("engine", engine.clone()),
                        ("page", page.clone()),
                        ("lang", lang.clone()),
                        ("fetchTop", fetch_top.clone()),
                        ("fetchChars", fetch_chars.clone()),
                    ]),
                    vec!["query"],
                )),
            ),
            ("maxResults", max_results),
            ("engine", engine),
            ("page", page),
            ("lang", lang),
            ("fetchTop", fetch_top),
            ("fetchChars", fetch_chars),
            ("timeoutMs", number_default(15000)),
        ]),
        vec![],
    )
}
fn web_fetch_schema() -> Value {
    let offset = integer_min(0);
    let max_chars = integer_min(1);
    let fallback = boolean_default(true);
    object_schema(
        prop(vec![
            ("url", string()),
            (
                "items",
                array_of(item_object(
                    prop(vec![
                        ("url", string()),
                        ("dump", enum_str(&web_dump_values(), None)),
                        ("timeoutMs", number()),
                        ("maxBytes", number()),
                        ("userAgent", string()),
                        ("offset", offset.clone()),
                        ("maxChars", max_chars.clone()),
                        ("fallback", fallback.clone()),
                    ]),
                    vec!["url"],
                )),
            ),
            (
                "dump",
                json!({"type": "string", "enum": web_dump_values(), "default": "markdown"}),
            ),
            ("timeoutMs", number_default(20000)),
            ("maxBytes", number_default(20000000)),
            ("maxRedirects", number_default(5)),
            ("userAgent", string()),
            ("offset", offset),
            ("maxChars", max_chars),
            ("fallback", fallback),
        ]),
        vec![],
    )
}
fn web_extract_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("html", string()),
                    ("path", string()),
                    (
                        "dump",
                        enum_str(
                            &["text", "markdown", "links", "readability"],
                            Some("markdown"),
                        ),
                    ),
                    ("baseUrl", string()),
                ]),
                vec![],
            )),
        )]),
        vec!["items"],
    )
}
fn download_schema() -> Value {
    object_schema(
        prop(vec![
            (
                "items",
                array_of(item_object(
                    prop(vec![
                        ("url", string()),
                        ("path", string()),
                        ("maxBytes", number()),
                        ("timeoutMs", number()),
                        ("overwrite", boolean_default(false)),
                    ]),
                    vec!["url", "path"],
                )),
            ),
            ("maxBytes", number()),
            ("timeoutMs", number()),
            ("maxRedirects", number_default(5)),
            ("userAgent", string()),
        ]),
        vec!["items"],
    )
}
fn mysql_query_schema() -> Value {
    object_schema(
        prop(vec![
            ("sql", string()),
            ("sql_path", string()),
            ("maxRows", integer_min(1)),
            ("timeout_ms", integer_min(1)),
        ]),
        vec![],
    )
}
fn redis_command_schema() -> Value {
    object_schema(
        prop(vec![
            ("target", string()),
            (
                "commands",
                json!({"type": "array", "minItems": 1, "maxItems": 100, "items": {"type": "array", "minItems": 1, "items": {"type": "string"}}}),
            ),
            ("db", integer_min(0)),
            ("scanAll", boolean_default(false)),
            ("maxItems", integer_min(1)),
            ("timeout_ms", integer_min(1)),
        ]),
        vec!["commands"],
    )
}
fn sqlite_query_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("sql", string()),
            ("sql_path", string()),
            ("params", json!({"type": "array"})),
            ("namedParams", json!({"type": "object"})),
            ("readOnly", boolean_default(false)),
            ("create", boolean_default(false)),
            ("transaction", boolean_default(false)),
            (
                "maxRows",
                json!({"type": "integer", "minimum": 1, "default": 1000}),
            ),
            (
                "timeout_ms",
                json!({"type": "integer", "minimum": 1, "default": 30000}),
            ),
        ]),
        vec!["path"],
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_mysql_query_only_when_configured() {
        let names = |with_mysql: bool| {
            build_tool_catalog(with_mysql, false)
                .iter()
                .map(|tool| tool["name"].as_str().unwrap_or_default().to_string())
                .collect::<Vec<_>>()
        };
        let base = if cfg!(windows) { 27 } else { 26 };
        assert_eq!(names(false).len(), base);
        assert!(!names(false).contains(&"mysql-query".to_string()));
        assert_eq!(names(true).len(), base + 1);
        let catalog = build_tool_catalog(true, false);
        let mysql = catalog
            .iter()
            .find(|tool| tool["name"] == "mysql-query")
            .unwrap();
        assert_eq!(mysql["annotations"]["readOnlyHint"], true);
        assert!(mysql["inputSchema"]["properties"]["sql"].is_object());
        assert!(mysql["_meta"]["anthropic/alwaysLoad"].is_null());
    }
    #[test]
    fn lists_redis_command_only_when_configured() {
        let base = build_tool_catalog(false, false).len();
        let catalog = build_tool_catalog(false, true);
        assert_eq!(catalog.len(), base + 1);
        assert!(
            !build_tool_catalog(false, false)
                .iter()
                .any(|tool| tool["name"] == "redis-command")
        );
        let redis = catalog
            .iter()
            .find(|tool| tool["name"] == "redis-command")
            .unwrap();
        assert_eq!(redis["annotations"]["readOnlyHint"], false);
        assert_eq!(redis["annotations"]["destructiveHint"], true);
        assert_eq!(redis["annotations"]["openWorldHint"], false);
        assert_eq!(redis["inputSchema"]["required"], json!(["commands"]));
        assert!(redis["_meta"]["anthropic/alwaysLoad"].is_null());
    }
    #[test]
    fn exposes_expected_tool_surface() {
        let tools = tool_catalog();
        let mut names = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        names.sort();
        let mut expected = vec![
            "dir-create",
            "dir-list",
            "file-diff",
            "file-edit",
            "file-edit-lines",
            "file-read",
            "file-read-line-range",
            "file-replace",
            "file-write",
            "git-add",
            "git-amend",
            "git-commit",
            "git-diff",
            "git-show",
            "git-status",
            "path-copy",
            "path-find",
            "path-move",
            "path-remove",
            "path-stat",
            "fs-search",
            "web-search",
            "web-fetch",
            "web-extract",
            "download-to-file",
            "sqlite-query",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        if cfg!(windows) {
            expected.push("proc-list".to_string());
        }
        expected.sort();
        assert_eq!(names, expected);
        assert!(tools.iter().all(|tool| {
            serde_json::to_string(&tool["inputSchema"])
                .unwrap()
                .contains("args_path")
        }));
    }
    #[test]
    fn marks_always_load_tools() {
        let tools = tool_catalog();
        let marked = tools
            .iter()
            .filter(|tool| tool["_meta"]["anthropic/alwaysLoad"] == json!(true))
            .map(|tool| tool["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        let mut expected = vec![
            "file-read",
            "file-read-line-range",
            "file-write",
            "dir-create",
            "dir-list",
            "path-copy",
            "path-remove",
            "fs-search",
            "path-find",
            "path-stat",
            "file-edit",
            "file-edit-lines",
            "file-diff",
            "git-diff",
            "git-show",
            "git-status",
            "web-search",
            "web-fetch",
            "web-extract",
            "download-to-file",
        ];
        if cfg!(windows) {
            expected.push("proc-list");
        }
        assert_eq!(marked, expected);
    }
    #[test]
    fn declares_result_size_from_output_budget() {
        let expected = host_output_bytes(ClientHost::ClaudeCode).min(MAX_RESULT_SIZE_CHARS);
        assert!(
            tool_catalog()
                .iter()
                .all(|tool| tool["_meta"]["anthropic/maxResultSizeChars"] == json!(expected))
        );
    }
    #[test]
    fn exposes_precise_line_range_schema() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "file-read-line-range")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        assert!(item_props.get("start_line").is_some());
        assert!(item_props.get("line_count").is_some());
        assert!(item_props.get("offset").is_none());
        assert!(item_props.get("length").is_none());
        assert!(item_props.get("isUrl").is_none());
    }
    // edit-lines must mirror the line-range tool: line positions are 1-based positive
    // integers, not a loose number() that lets fractional / zero values reach the handler.
    #[test]
    fn edit_lines_uses_strict_line_integers() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "file-edit-lines")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        for key in ["start_line", "end_line"] {
            assert_eq!(item_props[key]["type"], json!("integer"), "{key} type");
            assert_eq!(item_props[key]["minimum"], json!(1), "{key} minimum");
        }
    }
    // git-diff advertised autoExclude but no handler ever honored it; contextLines is now
    // wired to --unified, so it stays.
    #[test]
    fn git_diff_drops_dead_auto_exclude() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "git-diff")
            .unwrap();
        let props = &tool["inputSchema"]["properties"];

        assert!(props.get("autoExclude").is_none());
        assert!(props.get("includeUntracked").is_none());
        assert!(props.get("contextLines").is_some());
    }
    // file-read advertised an unused generic `options` bag; no handler ever read it.
    #[test]
    fn file_read_drops_dead_options() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "file-read")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        assert!(item_props.get("options").is_none());
        assert!(item_props.get("path").is_some());
    }
    // 호스트 표시 제목, 힌트 기본값 명시
    #[test]
    fn declares_titles_and_explicit_hints() {
        let tools = tool_catalog();
        let open_world = ["file-read", "web-search", "web-fetch", "download-to-file"];
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let annotations = &tool["annotations"];
            assert_eq!(tool["title"], annotations["title"], "{name}");
            assert_ne!(tool["title"], json!(name), "{name}");
            assert_eq!(
                annotations["openWorldHint"],
                json!(open_world.contains(&name)),
                "{name}"
            );
            if annotations["readOnlyHint"] == json!(false) {
                assert!(annotations["destructiveHint"].is_boolean(), "{name}");
            }
            let schema = serde_json::to_string(&tool["inputSchema"]).unwrap();
            assert!(!schema.contains("exclusiveMinimum"), "{name}");
        }
        let git_add = tools.iter().find(|tool| tool["name"] == "git-add").unwrap();
        assert_eq!(git_add["annotations"]["destructiveHint"], json!(true));
    }
    // git-diff check flag drives `git diff --check`; it must be advertised in the schema.
    #[test]
    fn git_diff_advertises_check() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "git-diff")
            .unwrap();
        assert!(tool["inputSchema"]["properties"].get("check").is_some());
    }
    // 미리보기 기본 꺼짐, 검색 도구 읽기 전용
    #[test]
    fn integrated_tools_declare_preview_and_hints() {
        let tools = tool_catalog();
        let find = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
        for name in ["file-edit", "file-edit-lines", "file-replace"] {
            let item_props =
                &find(name)["inputSchema"]["properties"]["items"]["items"]["properties"];
            assert_eq!(item_props["dryRun"]["default"], json!(false), "{name}");
        }
        for name in ["path-find", "file-diff"] {
            assert_eq!(
                find(name)["annotations"]["readOnlyHint"],
                json!(true),
                "{name}"
            );
        }
        let replace = &find("file-replace")["annotations"];
        assert_eq!(replace["readOnlyHint"], json!(false));
        assert_eq!(replace["destructiveHint"], json!(true));
    }
    // web-search: Bing-first engine enum and Bing-only page on top-level and items
    #[test]
    fn web_search_schema_offers_bing_and_page() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "web-search")
            .unwrap();
        let props = &tool["inputSchema"]["properties"];
        let item_props = &props["items"]["items"]["properties"];
        for search_props in [props, item_props] {
            let engine = &search_props["engine"];
            assert_eq!(
                engine["enum"],
                json!(["auto", "bing", "duckduckgo", "ddg", "google"])
            );
            assert_eq!(engine["default"], json!("auto"));
            assert!(
                engine["description"].as_str().unwrap().contains("Bing"),
                "{engine}"
            );
            let page = &search_props["page"];
            assert_eq!(page["type"], json!("integer"));
            assert_eq!(page["minimum"], json!(1));
            assert_eq!(page["maximum"], json!(10));
            assert_eq!(page["default"], json!(1));
            assert!(
                page["description"].as_str().unwrap().contains("Bing"),
                "{page}"
            );
        }
        for key in ["maxResults", "lang", "fetchTop", "fetchChars", "timeoutMs"] {
            assert!(props.get(key).is_some(), "{key}");
        }
        assert!(props.get("queries").is_some());
    }
}

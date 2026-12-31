//! tools.rs
//! protocol::catalog::tools
//!
//! Single source of truth for the public tool catalog (name, title, description, annotation, JSON input schema) exposed by tools/list.
//! Caches the fixed full catalog in OnceLock.
//! Marks the fixed always-load tool set with _meta {"anthropic/alwaysLoad": true} so
//! schema-deferring hosts expose those tools upfront; config.toml `[tools] defer` takes names out of that set.
//! Lists a shorter schema than the one that checks calls: rarely sent keys stay accepted without being listed.
//! A description says what the tool replaces, how to batch, what fails, and which neighbor fits better;
//! a parameter carries a note only where its name and type mislead.
//! Declares _meta {"anthropic/maxResultSizeChars"} from the server output budget so the host
//! keeps results inline instead of saving them to a file.
//!

use crate::core::client::ClientHost;
use crate::core::response::host_output_bytes;
use crate::core::settings::settings;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::sync::OnceLock;

static FULL_TOOL_CATALOG: OnceLock<Vec<Value>> = OnceLock::new();
static WIRE_TOOLS_JSON: OnceLock<String> = OnceLock::new();
static INPUT_SCHEMAS: OnceLock<HashMap<String, Value>> = OnceLock::new();
const ROOT_NOTE: &str = "Absolute base of relative paths";
// Claude Code 허용 상한
const MAX_RESULT_SIZE_CHARS: usize = 500_000;
const ALWAYS_LOAD: &[&str] = &[
    "read-whole-files",
    "search-file-contents",
    "find-paths-by-attributes",
    "edit-lines-by-number",
    "replace-text-block",
    "show-git-status",
    "show-git-diff",
    "show-folder-tree",
    "read-file-lines",
    "get-path-info",
    "show-git-revision",
    "write-file",
    "delete-path-permanently",
    "compare-two-files",
    "search-web",
    "fetch-page-text",
    "convert-html-to-text",
    "download-url-to-file",
    "list-processes",
];
// 받기만 하고 목록에는 없는 키: 인자 파일 참조, 참조 파일 구간
const UNLISTED_KEYS: &[&str] = &[
    "args_path",
    "args_offset",
    "args_length",
    "content_offset",
    "content_length",
    "old_string_offset",
    "old_string_length",
    "new_string_offset",
    "new_string_length",
    "replacement_offset",
    "replacement_length",
    "pattern_offset",
    "pattern_length",
    "messageOffset",
    "messageLength",
];
// 최상위에 같은 옵션이 있거나 실사용이 거의 없는 항목 키 (호출 2만 7천 건 기준), 전용 도구가 있는 옵션
const UNLISTED_ITEM_KEYS: &[(&str, &[&str])] = &[
    ("read-whole-files", &["isUrl", "allowMissing"]),
    ("read-file-lines", &["allowMissing"]),
    (
        "search-file-contents",
        &["encoding", "pattern_path", "timeout_ms", "wordMatch"],
    ),
    (
        "find-paths-by-attributes",
        &["empty", "minDepth", "timeout_ms"],
    ),
    (
        "search-web",
        &["engine", "lang", "fetchTop", "fetchChars", "timeoutMs"],
    ),
    (
        "fetch-page-text",
        &["timeoutMs", "maxBytes", "userAgent", "fallback"],
    ),
    ("download-url-to-file", &["maxBytes", "timeoutMs"]),
];
// 실사용이 거의 없거나 다른 키로 되는 최상위 키
const UNLISTED_TOP_KEYS: &[(&str, &[&str])] = &[
    ("search-web", &["items", "query", "lang", "timeoutMs"]),
    // 되풀이되는 폴더 경로가 적은 도구
    ("search-file-contents", &["root"]),
    ("find-paths-by-attributes", &["root"]),
    ("get-path-info", &["root"]),
    ("write-file", &["root"]),
    ("edit-lines-by-number", &["root"]),
    (
        "fetch-page-text",
        &[
            "fallback",
            "maxBytes",
            "maxRedirects",
            "timeoutMs",
            "userAgent",
        ],
    ),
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
        let tools = build_tool_catalog(settings().mysql.is_some(), !settings().redis.is_empty());
        publish_catalog(tools, &settings().deferred_tools)
    })
}
// 인자 검사용 (미설정 query-mysql-readonly, run-redis-command 포함)
pub fn input_schema(tool_name: &str) -> Option<&'static Value> {
    let schemas = INPUT_SCHEMAS.get_or_init(|| {
        build_tool_catalog(true, true)
            .into_iter()
            .filter_map(|mut tool| {
                let name = tool["name"].as_str()?.to_string();
                Some((name, tool["inputSchema"].take()))
            })
            .collect()
    });
    schemas.get(tool_name)
}
// query-mysql-readonly는 [mysql], run-redis-command는 [redis] 설정 시에만 노출
fn build_tool_catalog(with_mysql: bool, with_redis: bool) -> Vec<Value> {
    let mut tools = vec![
        tool(
            "read-whole-files",
            "Read Files",
            r#"Read whole files: text (UTF-8, UTF-16, EUC-KR), images, and PDF text; use instead of cat. First list every file you expect to need, then send them all in one paths[], such as {"root":"C:/repo","paths":["a.rs","b.rs"]}; one file per request wastes a round trip. For a part of a large file use read-file-lines, for the text of an HTML file convert-html-to-text. A cut item names the next offset; continue there instead of rereading."#,
            read_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "read-file-lines",
            "Read Line Ranges",
            r#"Read line ranges of text files with line numbers; use instead of sed -n, head, and tail. After a search, read the ranges around all useful hits in one items[], not hit by hit, such as {"root":"C:/repo","items":[{"path":"a.rs","start_line":40,"line_count":60},{"path":"b.log","tail_lines":30}]}. Without line_count it reads to the end of the file. A cut item names the next start_line."#,
            line_range_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "write-file",
            "Write Files",
            r#"Create, overwrite, or append to text files; use instead of a heredoc or echo. Put all files of one step in items[], such as {"items":[{"path":"C:/repo/a.md","content":"text"},{"path":"C:/repo/b.md","content":"text"}]}. No prior read is needed, and missing parent folders are created. The default mode rewrite replaces the whole file without asking and keeps its CRLF line ends. To change a part of a file, use replace-text-block."#,
            write_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "create-folder",
            "Create Directories",
            "Create directories, missing parents included, like mkdir -p; an existing one is no error. Not needed before write-file, copy-path, or move-path, which create parents themselves.",
            dir_create_schema(),
            false,
            Some(false),
            Some(false),
        ),
        tool(
            "show-folder-tree",
            "List Directories",
            "List directory trees to a chosen depth, like ls or tree; items[] takes several roots. Send it in the same message as the first searches, not before them. Depth 1 shows direct children only. Dot files are shown; node_modules, target, and .git are skipped. To filter by name, size, or time, or to sort, use find-paths-by-attributes.",
            dir_list_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "copy-path",
            "Copy Paths",
            "Copy files or directories, like cp. destination is the exact new path, not a folder to copy into; missing parents are created. A directory needs recursive:true, an existing destination force:true; a directory copied onto a directory merges into it.",
            copy_schema(),
            false,
            Some(false),
            Some(false),
        ),
        tool(
            "move-path",
            "Move Paths",
            "Move or rename files or directories, like mv. destination is the exact new path; missing parents are created, and a directory needs no recursive. An existing destination needs force:true, which still refuses to replace a non-empty directory.",
            move_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "delete-path-permanently",
            "Remove Paths",
            "Delete files or directories for good, like rm; there is no trash. Put all of them in paths[]. A directory needs recursive:true. A missing path is an error unless force is true. Of a link, only the link is removed.",
            remove_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "search-file-contents",
            "Search File Contents",
            r#"Search file contents by regex; use instead of rg or grep, also of rg -l, -c, -o (outputMode) and -v (invertMatch). Start here, not with pwd, ls, or a file list. Send one item for each thing the task needs, other spellings joined by |, all in one items[], such as {"items":[{"path":"src","pattern":"fn main|struct App","filePattern":"*.rs"},{"path":"app.log","pattern":"ERROR","afterLines":3}]}; path is a folder or one file. Hidden, gitignored, node_modules, and target files are skipped; when only they hold a match, the reply names them and the option that opens them. For file names, use find-paths-by-attributes."#,
            search_regex_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "find-paths-by-attributes",
            "Find Paths",
            r#"Find files and folders by name, extension, size, time, or type; use instead of find, fd, or ls -t. All filters of an item must hold, such as {"items":[{"path":"src","extension":"rs|toml","size":"+10k,-1m","sortBy":"modified","maxResults":20,"details":true}]}. Hidden, gitignored, node_modules, target, and .git entries are skipped; when only they match, the reply names the option that opens them, so leave those options out at first. For text inside files, use search-file-contents."#,
            path_find_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "get-path-info",
            "Path Metadata",
            "Check whether paths exist and get size and time, many in one call; use instead of ls -l, stat, or test -e. With allowMissing:true a missing path is reported, not an error. lines:true adds line count, line endings, and encoding, like wc -l and file; hash adds the SHA-256.",
            infos_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "replace-text-block",
            "Replace Text Blocks",
            "Replace exact text blocks in existing files; use instead of sed -i. Put all edits of one step, for one or many files, in items[]; no prior read is required. old_string is copied from the file with its indentation, without line numbers, and must match exactly once: add surrounding lines, or set replace_all. An empty new_string deletes the block. Items on one file apply in order; a failed item changes nothing, the others still apply. For a pattern, use replace-pattern-in-files.",
            edit_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "edit-lines-by-number",
            "Edit File Lines",
            "Replace, insert, or delete lines by the numbers that read-file-lines and search-file-contents show. replacement takes the place of start_line to end_line and is always required; an empty one deletes the lines. after:true inserts below end_line and removes nothing. Items on one file apply in order, each to the already changed file, so list them bottom-up. When the numbers may be stale, use replace-text-block.",
            edit_lines_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "replace-pattern-in-files",
            "Replace by Pattern",
            "Find and replace by regex, literal text, or syntax pattern in files, like sed -i or sd; one file per item, all files of one step in items[]. dryRun:true writes nothing and returns the diff with the number of replacements; when you do not know that number, leave out expectedReplacements. Case-sensitive unless ignoreCase is true. A regex replacement takes $1 and ${name}; before a letter write ${1}. If one item fails its check, no file is written; a pattern without a match fails only when expectedReplacements is set. For one known text block, use replace-text-block.",
            replace_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "compare-two-files",
            "Compare Files",
            "Compare two files, or a file with given text, as a unified diff, like diff -u; no git needed. An item takes path as the old side and exactly one of otherPath, content, or content_path as the new side. For changes in a repository, use show-git-diff.",
            file_diff_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "stage-git-changes",
            "Stage Git Files",
            "Stage changes, like git add. Name the files in paths[], relative to path; without paths, everything below path is staged, untracked files included. To add an ignored file, name it in paths[] with force:true; force without paths stages every ignored file, secrets included.",
            git_add_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "amend-git-commit",
            "Amend Git Commit",
            r#"Amend the last commit: message, author, or content. What is staged goes in; filesToStage adds only those files instead. Without a message the old one stays; a new one needs a Conventional Commit header such as "fix: short summary"."#,
            git_amend_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "commit-git-staged",
            "Create Git Commit",
            r#"Create a commit from what is staged. The message must start with a Conventional Commit header such as "fix: short summary", or the call is refused. filesToStage commits only those files, new ones included, relative to path, and leaves other staged entries staged."#,
            git_commit_schema(),
            false,
            Some(true),
            Some(false),
        ),
        tool(
            "show-git-diff",
            "Show Git Diff",
            "Show changes as a diff: working tree against index by default, index against HEAD with staged:true, one revision (source) against the working tree, or two (source, target). path only locates the repository: the diff covers all of it unless paths[] names files, relative to path. On a large change start with stat or nameOnly. Untracked files do not appear.",
            git_diff_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "show-git-revision",
            "Show Git Objects",
            "Show commits, or with filePath a file as it was at a revision, like git show. object is one revision (HEAD when omitted), objects[] several; stat returns a summary of the changed files. filePath is relative to path.",
            git_show_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "show-git-status",
            "Show Git Status",
            "Show the branch and the staged, changed, untracked, and conflicted files of the repository that holds path, like git status --porcelain --branch.",
            git_status_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "search-web",
            "Search the Web",
            "Search the web and return title, URL, and snippet. Put all queries of one step in queries[]. fetchTop:3 also returns the text of the top hits, which saves a fetch-page-text round. Operators such as site:, quotes, and -word work in the query.",
            web_search_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "fetch-page-text",
            "Fetch URLs",
            "Fetch web pages, JSON, or PDF text by URL; use instead of curl to read. Put several URLs in items[]. dump readability keeps only the article, links only the links, html the raw source. Limit long pages with maxChars; a cut body names the next offset. A refused page is tried by other routes, such as the Wayback Machine. Private network addresses are refused; localhost works. To save a file, use download-url-to-file.",
            web_fetch_schema(),
            true,
            None,
            Some(true),
        ),
        tool(
            "convert-html-to-text",
            "Extract HTML Content",
            "Turn a local HTML file (path) or HTML text (html) into markdown, text, links, or only the article, without network; far shorter than reading the raw markup with read-whole-files. Give exactly one of path and html per item. For a URL, use fetch-page-text.",
            web_extract_schema(),
            true,
            None,
            Some(false),
        ),
        tool(
            "download-url-to-file",
            "Download Files",
            "Download URLs to local files, like curl -o; several in one items[] call. path is the full target file, and missing parent folders are created. An existing file needs overwrite:true. Only a complete download is saved. To read a page, use fetch-page-text.",
            download_schema(),
            false,
            Some(true),
            Some(true),
        ),
    ];
    if cfg!(windows) {
        tools.push(tool(
            "list-processes",
            "List Processes",
            "List running Windows processes with PID and memory; use instead of tasklist. name is a glob on the whole image name: node finds node.exe, *node* every name that contains it. Command lines are not shown.",
            proc_list_schema(),
            true,
            None,
            Some(false),
        ));
    }
    tools.push(tool(
        "run-sqlite-sql",
        "Run SQLite SQL",
        "Run SQL on a local SQLite file, or on :memory:, and return rows as JSON lines; use instead of sqlite3. path and sql (or sql_path) are required. sql may hold several statements separated by semicolons, so a schema, inserts, and the final SELECT fit in one call. Writes apply at once: set readOnly:true to read, create:true for a new file in an existing folder, transaction:true to undo everything on an error. The tables are in sqlite_schema; dot-commands do not work.",
        sqlite_query_schema(),
        false,
        Some(true),
        Some(false),
    ));
    if with_mysql {
        tools.push(tool(
            "query-mysql-readonly",
            "Query MySQL",
            "Run one read-only SQL statement (SELECT, SHOW, DESCRIBE, EXPLAIN, or WITH) on the configured MySQL server. Look up the columns with DESCRIBE first, and put a small LIMIT on every SELECT. Values go into the SQL text; there are no parameters. EXPLAIN ANALYZE, locking reads, and functions such as SLEEP are refused.",
            mysql_query_schema(),
            true,
            None,
            Some(false),
        ));
    }
    if with_redis {
        tools.push(tool(
            "run-redis-command",
            "Run Redis Commands",
            r#"Run Redis commands on a server from config.toml, up to 100 in one call, each as an array, such as {"commands":[["GET","a"],["HGETALL","b"]]}. Writes apply at once. To list keys, use ["SCAN","0","MATCH","user:*"] with scanAll:true, not KEYS; a returned cursor other than 0 means more keys remain. Choose the database with db, not SELECT. Scripts, SUBSCRIBE, and commands such as CONFIG SET and SHUTDOWN are refused, but FLUSHDB, FLUSHALL, and CLIENT KILL do run. Outside MULTI, the first error stops the commands after it."#,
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
// 1a. Published view ----------------------------------------------------------
fn publish_catalog(mut tools: Vec<Value>, deferred: &[String]) -> Vec<Value> {
    for tool in &mut tools {
        let name = tool["name"].as_str().unwrap_or_default().to_string();
        let hidden_keys = |table: &'static [(&str, &[&str])]| {
            let row = table.iter().find(|(tool_name, _)| *tool_name == name);
            row.map_or(&[][..], |(_, keys)| *keys)
        };
        let item_keys = hidden_keys(UNLISTED_ITEM_KEYS);
        let top_keys = hidden_keys(UNLISTED_TOP_KEYS);
        let schema = &mut tool["inputSchema"];
        if let Some(rules) = schema["properties"].as_object_mut() {
            rules.retain(|key, _| !top_keys.contains(&key.as_str()));
        }
        let item_rules = schema.pointer_mut("/properties/items/items/properties");
        if let Some(rules) = item_rules.and_then(Value::as_object_mut) {
            rules.retain(|key, _| !item_keys.contains(&key.as_str()));
        }
        trim_schema(schema);
        if deferred.contains(&name)
            && let Some(meta) = tool["_meta"].as_object_mut()
        {
            meta.remove("anthropic/alwaysLoad");
        }
    }
    let is_listed = |name: &String| tools.iter().any(|tool| tool["name"] == name.as_str());
    for name in deferred.iter().filter(|name| !is_listed(name)) {
        eprintln!("rust-fs-mcp: tools.defer: `{name}` is not a listed tool");
    }
    tools
}
// 목록에서 빼도 뜻이 같은 선언 (꺼짐과 빈 배열 기본값, 최소 한 항목)
fn trim_schema(schema: &mut Value) {
    let Some(rule) = schema.as_object_mut() else {
        return;
    };
    let states_nothing = rule.get("default").is_some_and(|default| {
        *default == json!(false) || default.as_array().is_some_and(Vec::is_empty)
    });
    if states_nothing {
        rule.remove("default");
    }
    if rule.get("type").is_some_and(|kind| kind == "array") {
        rule.remove("minItems");
    }
    if let Some(items) = rule.get_mut("items") {
        trim_schema(items);
    }
    if let Some(properties) = rule.get_mut("properties").and_then(Value::as_object_mut) {
        properties.retain(|key, _| !UNLISTED_KEYS.contains(&key.as_str()));
        properties.values_mut().for_each(trim_schema);
    }
}
// 2. Tool entry ---------------------------------------------------------------
fn tool(
    name: &str,
    title: &str,
    description: &str,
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
      "description": description,
      "inputSchema": input_schema,
      "annotations": annotations
    })
}
// 3. Schema helpers -----------------------------------------------------------
// - additionalProperties 미선언: false면 opencode가 모르는 키를 조용히 지움
fn object_schema(properties: Map<String, Value>, required: Vec<&str>) -> Value {
    let mut props = properties;
    props.insert("args_path".to_string(), string());
    props.insert("args_offset".to_string(), integer_default(0));
    props.insert("args_length".to_string(), integer());
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(props));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
    Value::Object(schema)
}
fn item_object(properties: Map<String, Value>, required: Vec<&str>) -> Value {
    let mut schema = Map::new();
    schema.insert("type".to_string(), json!("object"));
    schema.insert("properties".to_string(), Value::Object(properties));
    if !required.is_empty() {
        schema.insert("required".to_string(), json!(required));
    }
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
fn integer() -> Value {
    json!({"type": "integer"})
}
fn integer_default(value: i64) -> Value {
    json!({"type": "integer", "default": value})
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
// 이름과 형식만으로 뜻을 알 수 없는 키의 설명
fn noted(mut rule: Value, note: &str) -> Value {
    rule["description"] = json!(note);
    rule
}
// 4. Public schemas -----------------------------------------------------------
fn read_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("isUrl", boolean_default(false)),
            (
                "offset",
                noted(integer_default(0), "In characters, not lines"),
            ),
            ("length", noted(integer(), "In characters")),
            ("pages", noted(string(), r#"PDF only: "3" or "2-5""#)),
            ("allowMissing", boolean()),
        ]),
        vec!["path"],
    )
}
fn read_schema() -> Value {
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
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
            ("tail_lines", noted(integer_min(1), "The last N lines")),
            ("allowMissing", boolean()),
        ]),
        vec!["path"],
    )
}
fn line_range_schema() -> Value {
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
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
            (
                "content_path",
                noted(string(), "File that holds the content, instead of content"),
            ),
            ("content", string()),
            ("content_offset", integer_default(0)),
            ("content_length", integer()),
            ("mode", enum_str(&["rewrite", "append"], Some("rewrite"))),
        ]),
        vec!["path"],
    )
}
fn write_schema() -> Value {
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("items", array_of(write_item_schema())),
        ]),
        vec![],
    )
}
fn dir_create_schema() -> Value {
    object_schema(prop(vec![("paths", string_array_min())]), vec![])
}
fn dir_item_schema() -> Value {
    item_object(
        prop(vec![
            ("path", string()),
            ("depth", integer_default(2)),
            (
                "maxEntries",
                noted(
                    integer_min(1),
                    "Omit for all; a cut list says truncated:true",
                ),
            ),
            (
                "excludePatterns",
                noted(
                    json!({"type": "array", "items": {"type": "string"}, "default": []}),
                    "Names with * and ?",
                ),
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
        vec![],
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
        vec![],
    )
}
fn move_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("source", string()),
                    ("destination", string()),
                    ("force", boolean_default(false)),
                ]),
                vec!["source", "destination"],
            )),
        )]),
        vec![],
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
            (
                "pattern",
                noted(string(), "Rust regex; literal:true for plain text"),
            ),
            ("pattern_path", string()),
            ("pattern_offset", integer_default(0)),
            ("pattern_length", integer()),
            (
                "filePattern",
                noted(string(), "Globs joined by |, such as *.rs|*.toml"),
            ),
            (
                "excludePatterns",
                noted(
                    json!({"type": "array", "items": {"type": "string"}, "default": []}),
                    r#"Globs, such as ["**/tests/**"]"#,
                ),
            ),
            (
                "ignoreCase",
                noted(
                    boolean(),
                    "Omit for smart case: a pattern without capitals ignores case",
                ),
            ),
            ("respectGitignore", boolean_default(true)),
            (
                "maxColumns",
                noted(
                    json!({"type": "integer", "minimum": 0, "default": 500}),
                    "Longest line shown; 0 for no limit",
                ),
            ),
            (
                "encoding",
                noted(string(), "Such as euc-kr; omit to detect"),
            ),
            ("literal", boolean_default(false)),
            ("wordMatch", boolean_default(false)),
            (
                "multiline",
                noted(
                    boolean_default(false),
                    "Needed for a pattern that spans lines",
                ),
            ),
            ("maxResults", integer_min(1)),
            ("includeHidden", boolean_default(false)),
            ("noDefaultExcludes", boolean_default(false)),
            (
                "contextLines",
                noted(
                    integer_default(2),
                    "Lines before and after a match; 0 for matches only",
                ),
            ),
            ("beforeLines", integer_min(0)),
            ("afterLines", integer_min(0)),
            (
                "outputMode",
                noted(
                    enum_str(
                        &["content", "files_with_matches", "count", "only_matching"],
                        Some("content"),
                    ),
                    "Like rg -l, -c, -o; count is matching lines per file",
                ),
            ),
            (
                "invertMatch",
                noted(boolean_default(false), "Lines without a match, like rg -v"),
            ),
            ("timeout_ms", number_default(25000)),
        ]),
        vec!["path"],
    )
}
fn search_regex_schema() -> Value {
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("items", array_of(search_regex_item_schema())),
        ]),
        vec![],
    )
}
fn infos_schema() -> Value {
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("allowMissing", boolean_default(false)),
            ("paths", string_array_min()),
            ("lines", boolean_default(false)),
            ("hash", enum_str(&["sha256"], None)),
        ]),
        vec![],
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
    let item = item_object(
        prop(vec![
            ("file_path", string()),
            ("start_line", integer_min(1)),
            (
                "end_line",
                noted(integer_min(1), "Inclusive; omit for start_line only"),
            ),
            ("replacement", string()),
            ("replacement_path", string()),
            ("replacement_offset", integer_default(0)),
            ("replacement_length", integer()),
            ("after", boolean_default(false)),
            (
                "expected_lines",
                noted(
                    integer(),
                    "Guard: line count of the range or of the whole file",
                ),
            ),
            ("dryRun", boolean_default(false)),
        ]),
        vec!["file_path", "start_line"],
    );
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("items", array_of(item)),
        ]),
        vec![],
    )
}
fn edit_schema() -> Value {
    let expected = json!({"type": "integer", "minimum": 1, "default": 1});
    let item = item_object(
        prop(vec![
            ("file_path", string()),
            ("old_string", string()),
            ("old_string_path", string()),
            ("old_string_offset", integer_default(0)),
            ("old_string_length", integer()),
            ("new_string", string()),
            ("new_string_path", string()),
            ("new_string_offset", integer_default(0)),
            ("new_string_length", integer()),
            ("expected_replacements", expected),
            ("replace_all", boolean_default(false)),
            ("dryRun", boolean_default(false)),
        ]),
        vec!["file_path"],
    );
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("items", array_of(item)),
        ]),
        vec![],
    )
}
fn replace_schema() -> Value {
    object_schema(
        prop(vec![(
            "items",
            array_of(item_object(
                prop(vec![
                    ("file_path", noted(string(), "One file, not a folder")),
                    ("pattern", string()),
                    ("pattern_path", string()),
                    ("pattern_offset", integer_default(0)),
                    ("pattern_length", integer()),
                    ("replacement", string()),
                    ("replacement_path", string()),
                    ("replacement_offset", integer_default(0)),
                    ("replacement_length", integer()),
                    (
                        "mode",
                        noted(
                            enum_str(&["regex", "literal", "ast"], Some("regex")),
                            "ast: ast-grep pattern such as foo($A)",
                        ),
                    ),
                    ("ignoreCase", boolean_default(false)),
                    (
                        "dotAll",
                        noted(boolean_default(false), ". also matches a newline"),
                    ),
                    ("wordMatch", boolean_default(false)),
                    (
                        "maxReplacements",
                        noted(
                            json!({"type": "integer", "minimum": 0, "default": 0}),
                            "0 for all",
                        ),
                    ),
                    (
                        "expectedReplacements",
                        noted(
                            integer_min(0),
                            "Guard: exact number of matches, not of lines",
                        ),
                    ),
                    (
                        "lang",
                        noted(string(), "ast only; omit to take it from the extension"),
                    ),
                    ("timeout_ms", number_default(25000)),
                    ("dryRun", boolean_default(false)),
                ]),
                vec!["file_path"],
            )),
        )]),
        vec![],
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
                    ("content_offset", integer_default(0)),
                    ("content_length", integer()),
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
        vec![],
    )
}
fn path_find_schema() -> Value {
    let item = item_object(
        prop(vec![
            ("path", string()),
            ("pattern", noted(string(), "Regex on the name")),
            (
                "glob",
                noted(
                    string(),
                    "On the name, or with / on the path below the root; | joins several",
                ),
            ),
            (
                "fullPath",
                noted(boolean_default(false), "Match on the path below the root"),
            ),
            (
                "ignoreCase",
                noted(
                    boolean(),
                    "Omit for smart case: a pattern without capitals ignores case",
                ),
            ),
            (
                "type",
                enum_str(&["any", "file", "directory", "symlink"], Some("any")),
            ),
            ("extension", noted(string(), "rs or rs|toml")),
            (
                "size",
                noted(string(), "+10k at least, -1m at most, +10k,-1m between"),
            ),
            (
                "changedWithin",
                noted(
                    string(),
                    "Age such as 2h or 7d, or a date such as 2026-11-01",
                ),
            ),
            (
                "changedBefore",
                noted(string(), "Same forms as changedWithin"),
            ),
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
                noted(
                    enum_str(&["path", "modified", "size", "lines"], Some("path")),
                    "modified: newest first; size and lines: largest first",
                ),
            ),
            ("lines", noted(boolean_default(false), "Adds line counts")),
            (
                "details",
                noted(boolean_default(false), "Adds size and time"),
            ),
            ("maxResults", integer_min(1)),
            ("timeout_ms", number_default(25000)),
        ]),
        vec!["path"],
    );
    object_schema(
        prop(vec![
            ("root", noted(string(), ROOT_NOTE)),
            ("items", array_of(item)),
        ]),
        vec![],
    )
}
fn git_add_schema() -> Value {
    object_schema(
        prop(vec![
            ("path", string()),
            ("paths", string_array()),
            ("all", boolean()),
            ("update", noted(boolean(), "Tracked files only")),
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
            ("messageOffset", integer_default(0)),
            ("messageLength", integer()),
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
            ("messageOffset", integer_default(0)),
            ("messageLength", integer()),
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
            ("target", noted(string(), "Second revision")),
            (
                "source",
                noted(string(), "Revision, or a range such as main..HEAD"),
            ),
            ("paths", string_array()),
            ("staged", boolean()),
            ("nameOnly", boolean()),
            ("stat", boolean()),
            (
                "check",
                noted(boolean(), "Only whitespace errors and conflict markers"),
            ),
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
    let engine = enum_str(
        &["auto", "google", "duckduckgo", "yandex", "seznam"],
        Some("auto"),
    );
    let fetch_top = json!({"type": "integer", "minimum": 0, "maximum": 5, "default": 0});
    let fetch_chars = json!({"type": "integer", "minimum": 1, "default": 3000});
    let lang = string();
    let timeout_ms = number_default(15000);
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
                        ("lang", lang.clone()),
                        ("fetchTop", fetch_top.clone()),
                        ("fetchChars", fetch_chars.clone()),
                        ("timeoutMs", timeout_ms.clone()),
                    ]),
                    vec!["query"],
                )),
            ),
            ("maxResults", max_results),
            ("engine", engine),
            ("lang", lang),
            ("fetchTop", fetch_top),
            ("fetchChars", fetch_chars),
            ("timeoutMs", timeout_ms),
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
                        ("maxBytes", integer()),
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
            ("maxBytes", integer_default(20000000)),
            ("maxRedirects", integer_default(5)),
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
                    ("baseUrl", noted(string(), "Resolves relative links")),
                ]),
                vec![],
            )),
        )]),
        vec![],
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
                        ("maxBytes", integer()),
                        ("timeoutMs", number()),
                        ("overwrite", boolean_default(false)),
                    ]),
                    vec!["url", "path"],
                )),
            ),
            ("maxBytes", integer()),
            ("timeoutMs", number()),
            ("maxRedirects", integer_default(5)),
            ("userAgent", string()),
        ]),
        vec![],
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
            (
                "target",
                noted(
                    string(),
                    "Server name in config.toml; needed only when several are set",
                ),
            ),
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
            ("path", noted(string(), "Database file or :memory:")),
            ("sql", string()),
            ("sql_path", string()),
            (
                "params",
                noted(
                    json!({"type": "array"}),
                    "Values for ?; every statement starts again at the first value, so insert many rows with one VALUES (?,?),(?,?)",
                ),
            ),
            (
                "namedParams",
                noted(
                    json!({"type": "object"}),
                    r#"Values for :name, such as {"name":1}"#,
                ),
            ),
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
        assert!(!names(false).contains(&"query-mysql-readonly".to_string()));
        assert_eq!(names(true).len(), base + 1);
        let catalog = build_tool_catalog(true, false);
        let mysql = catalog
            .iter()
            .find(|tool| tool["name"] == "query-mysql-readonly")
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
                .any(|tool| tool["name"] == "run-redis-command")
        );
        let redis = catalog
            .iter()
            .find(|tool| tool["name"] == "run-redis-command")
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
            "create-folder",
            "show-folder-tree",
            "compare-two-files",
            "replace-text-block",
            "edit-lines-by-number",
            "read-whole-files",
            "read-file-lines",
            "replace-pattern-in-files",
            "write-file",
            "stage-git-changes",
            "amend-git-commit",
            "commit-git-staged",
            "show-git-diff",
            "show-git-revision",
            "show-git-status",
            "copy-path",
            "find-paths-by-attributes",
            "move-path",
            "delete-path-permanently",
            "get-path-info",
            "search-file-contents",
            "search-web",
            "fetch-page-text",
            "convert-html-to-text",
            "download-url-to-file",
            "run-sqlite-sql",
        ]
        .into_iter()
        .map(str::to_string)
        .collect::<Vec<_>>();
        if cfg!(windows) {
            expected.push("list-processes".to_string());
        }
        expected.sort();
        assert_eq!(names, expected);
    }
    // 목록에서 뺀 키도 검사 스키마에는 남아 호출이 거부되지 않음
    #[test]
    fn unlisted_keys_stay_in_the_call_check() {
        for tool in tool_catalog() {
            let name = tool["name"].as_str().unwrap();
            let checked = input_schema(name).unwrap();
            let listed = &tool["inputSchema"];
            for part in ["", "/properties/items/items"] {
                // 목록에서 items 를 통째로 띀 도구는 항목 모양이 없음
                if !part.is_empty() && listed.pointer("/properties/items").is_none() {
                    continue;
                }
                let keys = |schema: &Value| -> Vec<String> {
                    let rules = schema.pointer(&format!("{part}/properties"));
                    let rules = rules.and_then(Value::as_object).into_iter().flatten();
                    rules.map(|(key, _)| key.clone()).collect()
                };
                let (shown, accepted) = (keys(listed), keys(checked));
                assert!(shown.iter().all(|key| accepted.contains(key)), "{name}");
                for key in accepted.iter().filter(|key| !shown.contains(key)) {
                    let table = if part.is_empty() {
                        UNLISTED_TOP_KEYS
                    } else {
                        UNLISTED_ITEM_KEYS
                    };
                    let row = table.iter().find(|(tool, _)| *tool == name);
                    let is_whole = !part.is_empty() && shown.is_empty();
                    let named =
                        is_whole || row.is_some_and(|(_, keys)| keys.contains(&key.as_str()));
                    assert!(
                        named || UNLISTED_KEYS.contains(&key.as_str()),
                        "{name} {key}"
                    );
                }
                let required =
                    |schema: &Value| schema.pointer(&format!("{part}/required")).cloned();
                assert_eq!(required(listed), required(checked), "{name}");
            }
            let text = listed.to_string();
            for gone in ["args_", "_offset\"", "_length\"", "additionalProperties"] {
                assert!(!text.contains(gone), "{name} {gone}");
            }
            assert!(checked["properties"]["args_path"].is_object(), "{name}");
        }
        // 값이 있는 기본값은 유지
        let tools = tool_catalog();
        let search = tools
            .iter()
            .find(|tool| tool["name"] == "search-file-contents")
            .unwrap();
        let rules = &search["inputSchema"]["properties"]["items"]["items"]["properties"];
        assert_eq!(rules["respectGitignore"]["default"], true);
        assert_eq!(rules["contextLines"]["default"], 2);
        assert!(rules["literal"]["default"].is_null());
    }
    // 설명 없는 도구는 클라이언트 모델이 셸로 대신함, 바로 싣는 글은 모든 세션과 하위 에이전트가 부담
    #[test]
    fn descriptions_stay_within_the_context_budget() {
        let tools = publish_catalog(build_tool_catalog(true, true), &[]);
        let mut upfront = 0;
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let length = tool["description"].as_str().map_or(0, str::len);
            assert!((100..=700).contains(&length), "{name} {length}");
            if tool["_meta"]["anthropic/alwaysLoad"] == json!(true) {
                upfront += length + tool["inputSchema"].to_string().len();
            }
        }
        assert!(upfront <= 16_000, "{upfront}");
    }
    #[test]
    fn deferred_names_leave_the_upfront_set_only() {
        let deferred = ["show-git-revision".to_string(), "no-such-tool".to_string()];
        let tools = publish_catalog(build_tool_catalog(false, false), &deferred);
        assert_eq!(tools.len(), build_tool_catalog(false, false).len());
        for tool in &tools {
            let name = tool["name"].as_str().unwrap();
            let upfront = tool["_meta"]["anthropic/alwaysLoad"] == json!(true);
            assert_eq!(
                upfront,
                ALWAYS_LOAD.contains(&name) && name != "show-git-revision",
                "{name}"
            );
            assert!(
                tool["_meta"]["anthropic/maxResultSizeChars"].is_u64(),
                "{name}"
            );
        }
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
            "read-whole-files",
            "read-file-lines",
            "write-file",
            "show-folder-tree",
            "delete-path-permanently",
            "search-file-contents",
            "find-paths-by-attributes",
            "get-path-info",
            "replace-text-block",
            "edit-lines-by-number",
            "compare-two-files",
            "show-git-diff",
            "show-git-revision",
            "show-git-status",
            "search-web",
            "fetch-page-text",
            "convert-html-to-text",
            "download-url-to-file",
        ];
        if cfg!(windows) {
            expected.push("list-processes");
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
            .find(|tool| tool["name"] == "read-file-lines")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        assert!(item_props.get("start_line").is_some());
        assert!(item_props.get("line_count").is_some());
        assert!(item_props.get("offset").is_none());
        assert!(item_props.get("length").is_none());
        assert!(item_props.get("isUrl").is_none());
    }
    // 항목별 선언은 배치 공용 선언과 같은 모양
    #[test]
    fn web_search_items_mirror_the_shared_options() {
        let schema = web_search_schema();
        let shared = &schema["properties"];
        let item = &shared["items"]["items"]["properties"];
        for name in [
            "maxResults",
            "engine",
            "lang",
            "fetchTop",
            "fetchChars",
            "timeoutMs",
        ] {
            assert!(item[name].is_object(), "{name}");
            assert_eq!(item[name], shared[name], "{name}");
        }
        assert_eq!(
            shared["engine"]["enum"],
            json!(["auto", "google", "duckduckgo", "yandex", "seznam"])
        );
    }
    // edit-lines must mirror the line-range tool: line positions are 1-based positive
    // integers, not a loose number() that lets fractional / zero values reach the handler.
    #[test]
    fn edit_lines_uses_strict_line_integers() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "edit-lines-by-number")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        for key in ["start_line", "end_line"] {
            assert_eq!(item_props[key]["type"], json!("integer"), "{key} type");
            assert_eq!(item_props[key]["minimum"], json!(1), "{key} minimum");
        }
    }
    // show-git-diff advertised autoExclude but no handler ever honored it; contextLines is now
    // wired to --unified, so it stays.
    #[test]
    fn git_diff_drops_dead_auto_exclude() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "show-git-diff")
            .unwrap();
        let props = &tool["inputSchema"]["properties"];

        assert!(props.get("autoExclude").is_none());
        assert!(props.get("includeUntracked").is_none());
        assert!(props.get("contextLines").is_some());
    }
    // read-whole-files advertised an unused generic `options` bag; no handler ever read it.
    #[test]
    fn file_read_drops_dead_options() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "read-whole-files")
            .unwrap();
        let item_props = &tool["inputSchema"]["properties"]["items"]["items"]["properties"];

        assert!(item_props.get("options").is_none());
        assert!(item_props.get("path").is_some());
    }
    // 호스트 표시 제목, 힌트 기본값 명시
    #[test]
    fn declares_titles_and_explicit_hints() {
        let tools = tool_catalog();
        let open_world = [
            "read-whole-files",
            "search-web",
            "fetch-page-text",
            "download-url-to-file",
        ];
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
        let git_add = tools
            .iter()
            .find(|tool| tool["name"] == "stage-git-changes")
            .unwrap();
        assert_eq!(git_add["annotations"]["destructiveHint"], json!(true));
    }
    // show-git-diff check flag drives `git diff --check`; it must be advertised in the schema.
    #[test]
    fn git_diff_advertises_check() {
        let tools = tool_catalog();
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == "show-git-diff")
            .unwrap();
        assert!(tool["inputSchema"]["properties"].get("check").is_some());
    }
    // 미리보기 기본 꺼짐, 검색 도구 읽기 전용
    #[test]
    fn integrated_tools_declare_preview_and_hints() {
        let tools = tool_catalog();
        let find = |name: &str| tools.iter().find(|tool| tool["name"] == name).unwrap();
        for name in [
            "replace-text-block",
            "edit-lines-by-number",
            "replace-pattern-in-files",
        ] {
            let checked = input_schema(name).unwrap();
            let item_props = &checked["properties"]["items"]["items"]["properties"];
            assert_eq!(item_props["dryRun"]["default"], json!(false), "{name}");
        }
        for name in ["find-paths-by-attributes", "compare-two-files"] {
            assert_eq!(
                find(name)["annotations"]["readOnlyHint"],
                json!(true),
                "{name}"
            );
        }
        let replace = &find("replace-pattern-in-files")["annotations"];
        assert_eq!(replace["readOnlyHint"], json!(false));
        assert_eq!(replace["destructiveHint"], json!(true));
    }
}

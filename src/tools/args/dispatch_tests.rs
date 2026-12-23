//! dispatch_tests.rs
//! tools::args::dispatch_tests
//!
//! Argument handling proven through dispatch_tool_call: an option either works or the whole call is refused untouched.
//!

use super::arg_shape::absorb_arg_shape;
use crate::protocol::catalog::{input_schema, tool_catalog};
use crate::tools::dispatch_tool_call;
use serde_json::{Value, json};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const BODY: &str = "one\ntwo\nthree\nfour\n";

struct Sandbox {
    root: PathBuf,
}
impl Sandbox {
    fn open(label: &str) -> Self {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("arg-schema-{label}-{}", stamp.as_nanos()));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), BODY).unwrap();
        fs::write(root.join("b.txt"), BODY).unwrap();
        fs::write(root.join("body.txt"), "TWO\n").unwrap();
        Self { root }
    }
    fn path(&self, name: &str) -> String {
        self.root.join(name).display().to_string()
    }
    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap()
    }
}
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

// 1. Call outcomes ------------------------------------------------------------
fn accepted(tool: &str, args: Value) -> String {
    let response = dispatch_tool_call(tool, Some(args.clone()));
    assert_ne!(response["isError"], true, "{tool} {args}: {response}");
    response.to_string()
}
fn refused(tool: &str, args: Value, hints: &[&str]) {
    let response = dispatch_tool_call(tool, Some(args.clone()));
    assert_eq!(response["isError"], true, "{tool} {args}: {response}");
    let reason = response["_meta"]["fsMcpResult"]["errorMessage"]
        .as_str()
        .unwrap_or_default();
    for hint in hints {
        assert!(reason.contains(hint), "{tool} {args}: {reason}");
    }
    assert!(!reason.contains('\n') && reason.len() < 400, "{reason}");
}

// 2. Writes that ignored an option --------------------------------------------
#[test]
fn dry_run_never_writes_whatever_its_form() {
    let sandbox = Sandbox::open("dry-run");
    let path = sandbox.path("a.txt");
    let calls = [
        (
            "file-edit",
            json!({ "file_path": path, "old_string": "two", "new_string": "2" }),
        ),
        (
            "file-edit-lines",
            json!({ "file_path": path, "start_line": 2, "replacement": "2" }),
        ),
        (
            "file-replace",
            json!({ "file_path": path, "pattern": "two", "replacement": "2" }),
        ),
    ];
    for (tool, item) in calls {
        let mut inside = item.clone();
        inside["dryRun"] = json!("true");
        accepted(tool, json!({ "items": [inside] }));
        accepted(tool, json!({ "items": [item], "dryRun": true }));
        accepted(tool, json!({ "items": [item], "dry_run": "true" }));
        let mut misspelled = item.clone();
        misspelled["dryRn"] = json!(true);
        refused(tool, json!({ "items": [misspelled] }), &["dryRn", "dryRun"]);
        let mut opposite = item.clone();
        opposite["dryRun"] = json!(false);
        refused(
            tool,
            json!({ "items": [opposite], "dryRun": true }),
            &["dryRun"],
        );
        assert_eq!(sandbox.text("a.txt"), BODY, "{tool}");
    }
}
#[test]
fn append_in_any_form_keeps_the_existing_text() {
    let sandbox = Sandbox::open("append");
    let path = sandbox.path("a.txt");
    let item = json!({ "path": path, "content": "five\n" });
    let mut capital = item.clone();
    capital["mode"] = json!("Append");
    let mut flag = item.clone();
    flag["append"] = json!(true);
    let calls = [
        json!({ "items": [capital] }),
        json!({ "items": [flag] }),
        json!({ "items": [item], "mode": "append" }),
        json!({ "items": [item], "append": "true" }),
        json!({ "path": path, "content": "five\n", "append": true }),
    ];
    for (index, call) in calls.into_iter().enumerate() {
        accepted("file-write", call);
        let expected = format!("{BODY}{}", "five\n".repeat(index + 1));
        assert_eq!(sandbox.text("a.txt"), expected, "call {index}");
    }
    let before = sandbox.text("a.txt");
    let mut unknown = item.clone();
    unknown["mode"] = json!("apend");
    refused("file-write", json!({ "items": [unknown] }), &["append"]);
    let mut clash = item.clone();
    clash["mode"] = json!("rewrite");
    clash["append"] = json!(true);
    refused("file-write", json!({ "items": [clash] }), &["mode"]);
    assert_eq!(sandbox.text("a.txt"), before);
}
#[test]
fn line_edit_options_apply_or_refuse() {
    let sandbox = Sandbox::open("lines");
    let path = sandbox.path("a.txt");
    refused(
        "file-edit-lines",
        json!({ "items": [{ "file_path": path, "start_line": 1, "replacement": "x", "expected_lines": "many" }] }),
        &["expected_lines", "whole number", "many"],
    );
    refused(
        "file-edit-lines",
        json!({ "items": [{ "file_path": path, "start_line": 1, "end_line": 1.5, "replacement": "x" }] }),
        &["end_line"],
    );
    assert_eq!(sandbox.text("a.txt"), BODY);
    accepted(
        "file-edit-lines",
        json!({ "items": [{ "file_path": path, "start_line": 1, "end_line": 3.0, "replacement": "x" }] }),
    );
    assert_eq!(sandbox.text("a.txt"), "x\nfour\n");
    let other = sandbox.path("b.txt");
    accepted(
        "file-edit-lines",
        json!({ "items": [{ "file_path": other, "start_line": 2, "replacement": "", "replacement_path": sandbox.path("body.txt") }] }),
    );
    assert_eq!(sandbox.text("b.txt"), "one\nTWO\nthree\nfour\n");
}
#[test]
fn literal_flag_on_replace_is_not_a_regex() {
    let sandbox = Sandbox::open("literal");
    let path = sandbox.path("a.txt");
    fs::write(&path, "a.b\naxb\n").unwrap();
    accepted(
        "file-replace",
        json!({ "items": [{ "file_path": path, "pattern": "a.b", "replacement": "Z", "literal": true }] }),
    );
    assert_eq!(sandbox.text("a.txt"), "Z\naxb\n");
    refused(
        "file-replace",
        json!({ "items": [{ "file_path": path, "pattern": "a", "replacement": "Z", "literal": true, "mode": "regex" }] }),
        &["mode"],
    );
    assert_eq!(sandbox.text("a.txt"), "Z\naxb\n");
}
#[test]
fn one_bad_item_stops_the_whole_batch() {
    let sandbox = Sandbox::open("batch");
    let (first, second) = (sandbox.path("a.txt"), sandbox.path("b.txt"));
    refused(
        "file-write",
        json!({ "items": [{ "path": first, "content": "x" }, { "path": second }] }),
        &["items[1]", "content is missing", "\"path\":"],
    );
    refused(
        "file-edit",
        json!({ "items": [
            { "file_path": first, "old_string": "one", "new_string": "1" },
            { "file_path": second, "old_string": "one" }
        ] }),
        &["items[1]", "new_string is missing", "\"old_string\":"],
    );
    refused(
        "file-edit-lines",
        json!({ "items": [{ "file_path": first, "start_line": 1 }] }),
        &["items[0]", "replacement is missing"],
    );
    refused(
        "file-edit",
        json!({ "items": [false, true] }),
        &["items[0] must be an object", "not false", "\"file_path\":"],
    );
    refused(
        "path-remove",
        json!({ "paths": [first, 7], "path": second }),
        &["path"],
    );
    refused("path-remove", json!({ "paths": [first, ""] }), &["path"]);
    assert_eq!(sandbox.text("a.txt"), BODY);
    assert_eq!(sandbox.text("b.txt"), BODY);
}
#[test]
fn payload_references_have_one_meaning() {
    let sandbox = Sandbox::open("payload");
    let (path, body) = (sandbox.path("a.txt"), sandbox.path("body.txt"));
    // 빈 경로 = 미지정, 인라인 옆 length = 무의미한 자기 계산값
    accepted(
        "file-edit",
        json!({ "items": [{ "file_path": path, "old_string": "two", "old_string_path": "", "old_string_offset": 0, "old_string_length": 2, "new_string": "2" }] }),
    );
    assert_eq!(sandbox.text("a.txt"), "one\n2\nthree\nfour\n");
    refused(
        "file-edit",
        json!({ "items": [{ "file_path": path, "old_string": "one", "old_string_path": body, "new_string": "1" }] }),
        &["old_string", "old_string_path"],
    );
    refused(
        "file-write",
        json!({ "items": [{ "path": path, "content": "abc", "content_offset": 1 }] }),
        &["content_offset", "content_path"],
    );
    assert_eq!(sandbox.text("a.txt"), "one\n2\nthree\nfour\n");
    let found = accepted(
        "fs-search",
        json!({ "path": sandbox.path(""), "pattern": "three", "pattern_path": "" }),
    );
    assert!(found.contains("three"), "{found}");
}

// 3. Reads that ignored an option ---------------------------------------------
#[test]
fn metadata_and_find_options_reach_the_tool() {
    let sandbox = Sandbox::open("reads");
    let path = sandbox.path("a.txt");
    refused("path-stat", json!({ "paths": [path, true] }), &["paths[1]"]);
    let listed = accepted(
        "path-stat",
        json!({ "items": [{ "path": path, "lines": true }] }),
    );
    assert!(listed.contains("lineCount"), "{listed}");
    let found = accepted(
        "path-find",
        json!({ "path": sandbox.path(""), "glob": "a.txt", "lines": true }),
    );
    let nested = accepted(
        "path-find",
        json!({ "items": [{ "path": sandbox.path(""), "glob": "a.txt", "lines": true }] }),
    );
    assert_eq!(
        found.contains("lineCount"),
        nested.contains("lineCount"),
        "{found}"
    );
    assert!(
        found.contains("\\t4") || found.contains("lineCount"),
        "{found}"
    );
    refused(
        "file-read",
        json!({ "items": [{ "path": path, "offset": 2, "limit": 1 }] }),
        &["limit", "file-read-line-range"],
    );
    // 스키마 선언만 확인 (적용은 검색 도구 몫)
    accepted(
        "fs-search",
        json!({ "items": [{ "path": path, "pattern": "one", "excludePatterns": ["*.md"] }] }),
    );
    let searched = accepted(
        "fs-search",
        json!({ "path": sandbox.path(""), "pattern": "two", "glob": "b.txt" }),
    );
    assert!(
        searched.contains("b.txt") && !searched.contains("a.txt"),
        "{searched}"
    );
    let missing = sandbox.path("missing");
    let item = json!({ "path": missing, "allowMissing": true });
    accepted("dir-list", json!({ "items": [item] }));
    refused(
        "dir-list",
        json!({ "items": [item, { "path": missing, "allowMissing": false }] }),
        &["items[1]", "allowMissing"],
    );
}
#[test]
fn line_windows_accept_the_recorded_shapes() {
    let sandbox = Sandbox::open("windows");
    let path = sandbox.path("a.txt");
    let windows = [
        json!({ "path": path, "start_line": 2, "end_line": 3 }),
        json!({ "file_path": path, "start_line": "2", "line_count": "2" }),
    ];
    for window in windows {
        for call in [window.clone(), json!({ "items": [window] })] {
            let read = accepted("file-read-line-range", call);
            assert!(
                read.contains("2: two") && read.contains("3: three"),
                "{read}"
            );
            assert!(
                !read.contains("1: one") && !read.contains("4: four"),
                "{read}"
            );
        }
    }
    for extra in [
        json!({}),
        json!({ "line_count": 3 }),
        json!({ "start_line": 1 }),
    ] {
        let mut window = extra;
        window["path"] = json!(path);
        window["tail_lines"] = json!(1);
        let tail = accepted("file-read-line-range", json!({ "items": [window] }));
        assert!(
            tail.contains("4: four") && !tail.contains("3: three"),
            "{tail}"
        );
    }
    let forms = ["\"start_line\":2,\"line_count\":2", "{\"tail_lines\":2}"];
    refused(
        "file-read-line-range",
        json!({ "items": [{ "path": path, "start_line": 2, "tail_lines": 2 }] }),
        &forms,
    );
    refused(
        "file-read-line-range",
        json!({ "path": path, "start_line": 2, "line_count": 4, "tail_lines": 2 }),
        &forms,
    );
    let shared = accepted(
        "file-read-line-range",
        json!({ "paths": [path, sandbox.path("b.txt")], "start_line": 4 }),
    );
    assert!(!shared.contains("1: one"), "{shared}");
    let read = accepted("file-read", json!({ "file_path": path, "maxChars": 3 }));
    assert!(read.contains("one") && !read.contains("three"), "{read}");
}

// 4. Whole catalog ------------------------------------------------------------
#[test]
fn every_tool_refuses_what_its_schema_does_not_accept() {
    let listed = tool_catalog();
    let names = listed.iter().filter_map(|tool| tool["name"].as_str());
    for name in names.chain(["mysql-query", "redis-command"]) {
        // 1. 최소 호출
        let minimal = minimal_call(name);
        let shaped = absorb_arg_shape(name, minimal.clone());
        assert!(shaped.is_ok(), "{name} {minimal}: {shaped:?}");

        // 2. 모르는 키 (최상위, 항목)
        let mut calls = vec![(with_key(&minimal, None, "zzUnknown", json!(1)), "zzUnknown")];
        let in_item = minimal["items"][0].is_object();
        if in_item {
            let call = with_key(&minimal, Some("items"), "zzUnknown", json!(1));
            calls.push((call, "zzUnknown"));
        }

        // 3. 키마다 틀린 형식, 틀린 선택값
        let top = input_schema(name).unwrap()["properties"]
            .as_object()
            .unwrap();
        let inner = top.get("items").map(|items| &items["items"]["properties"]);
        let inner = inner.and_then(Value::as_object).filter(|_| in_item);
        let top_rules = top.iter().map(|(key, rule)| (None, key, rule));
        let rules = inner.into_iter().flatten();
        let rules = rules.map(|(key, rule)| (Some("items"), key, rule));
        for (level, key, rule) in top_rules.chain(rules) {
            if key.starts_with("args_") {
                continue;
            }
            let kind = rule["type"].as_str().unwrap();
            let wrong = match kind {
                "string" => json!({ "a": 1 }),
                "array" | "object" => json!(true),
                _ => json!("many"),
            };
            calls.push((with_key(&minimal, level, key, wrong), key));
            if rule["enum"].is_array() {
                calls.push((with_key(&minimal, level, key, json!("zz")), key));
            }
            if matches!(kind, "integer" | "number") {
                calls.push((with_key(&minimal, level, key, json!(-1)), key));
            }
            if kind == "integer" {
                calls.push((with_key(&minimal, level, key, json!(1.5)), key));
            }
        }

        // 4. 짧은 한 줄 거부
        for (call, key) in calls {
            let reason = absorb_arg_shape(name, call.clone()).expect_err(&format!("{name} {call}"));
            assert!(reason.contains(key), "{name} {call}: {reason}");
            assert!(!reason.contains('\n') && reason.len() < 500, "{reason}");
        }
    }
}
fn minimal_call(name: &str) -> Value {
    match name {
        "file-read" | "file-read-line-range" => json!({ "items": [{ "path": "C:/a" }] }),
        "dir-create" | "path-stat" => json!({ "paths": ["C:/a"] }),
        "dir-list" | "path-remove" | "path-find" | "file-diff" => {
            json!({ "items": [{ "path": "C:/a" }] })
        }
        "file-write" => json!({ "items": [{ "path": "C:/a", "content": "" }] }),
        "path-copy" | "path-move" => json!({ "items": [{ "source": "a", "destination": "b" }] }),
        "fs-search" => json!({ "items": [{ "path": "C:/a", "pattern": "x" }] }),
        "file-edit" => {
            json!({ "items": [{ "file_path": "C:/a", "old_string": "x", "new_string": "" }] })
        }
        "file-edit-lines" => {
            json!({ "items": [{ "file_path": "C:/a", "start_line": 1, "replacement": "" }] })
        }
        "file-replace" => {
            json!({ "items": [{ "file_path": "C:/a", "pattern": "x", "replacement": "" }] })
        }
        "git-commit" => json!({ "path": "C:/r", "message": "m" }),
        "web-search" => json!({ "items": [{ "query": "x" }] }),
        "web-fetch" => json!({ "items": [{ "url": "https://a.test" }] }),
        "web-extract" => json!({ "items": [{ "html": "<p>" }] }),
        "download-to-file" => json!({ "items": [{ "url": "https://a.test", "path": "C:/a" }] }),
        "sqlite-query" => json!({ "path": "C:/a.db", "sql": "SELECT 1" }),
        "mysql-query" => json!({ "sql": "SELECT 1" }),
        "redis-command" => json!({ "commands": [["PING"]] }),
        "proc-list" => json!({}),
        // git-add, git-amend, git-diff, git-show, git-status
        _ => json!({ "path": "C:/r" }),
    }
}
fn with_key(minimal: &Value, level: Option<&str>, key: &str, value: Value) -> Value {
    let mut call = minimal.clone();
    let target = match level {
        Some(level) => &mut call[level][0],
        None => &mut call,
    };
    target[key] = value;
    call
}

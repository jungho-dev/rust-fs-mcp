//! panic_tests.rs
//! protocol::jsonrpc::panic_tests
//!
//! Tests that a panic inside a tool call becomes an error reply and leaves the stdio server running.
//!

use super::server::{handle_line, run};
use crate::core::call::cancel::active_tools;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const PANIC_TOOL: &str = "panic-on-request";
const PANIC_TEXT: &str = "DUMMY-IN-PANIC";
const REPLY_LIMIT: Duration = Duration::from_secs(20);

// 도구 실행 자리의 고의 panic
pub(super) fn panic_on_request(tool: &str) {
    assert!(tool != PANIC_TOOL, "{PANIC_TEXT}");
}
fn tool_call(id: usize, tool: &str, arguments: Value) -> String {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": arguments } })
        .to_string()
}
fn assert_names_the_tool(reply: &Value) {
    assert_eq!(reply["error"]["code"], -32603, "{reply}");
    let message = reply["error"]["message"].as_str().unwrap();
    assert!(message.contains(PANIC_TOOL), "{message}");
    assert!(!message.contains(PANIC_TEXT), "{message}");
}

#[test]
#[ignore = "child process of the panic tests"]
fn panic_server_child() {
    run().unwrap();
}
#[test]
fn panicking_call_is_answered_with_its_name() {
    let reply = handle_line(&tool_call(7, PANIC_TOOL, json!({}))).unwrap();
    assert_eq!(reply["id"], 7);
    assert_names_the_tool(&reply);
    assert!(active_tools().iter().all(|tool| tool != PANIC_TOOL));
}
// 실행 자리보다 많은 panic
#[test]
fn server_outlives_more_panics_than_it_has_slots() {
    const PANICS: usize = 200;
    let mut server = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "protocol::jsonrpc::panic_tests::panic_server_child",
        ])
        .args(["--ignored", "--nocapture", "--test-threads=1"])
        .env("RUST_FS_MCP_CONFIG", "none")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let output = BufReader::new(server.stdout.take().unwrap());
    let (reply_tx, replies) = mpsc::channel();
    thread::spawn(move || {
        for line in output.lines().map_while(Result::ok) {
            let reply = line
                .find('{')
                .and_then(|start| serde_json::from_str::<Value>(&line[start..]).ok());
            if reply.is_some_and(|reply| reply_tx.send(reply).is_err()) {
                break;
            }
        }
    });

    // 1. 전부 panic
    let mut input = server.stdin.take().unwrap();
    for id in 0..PANICS {
        writeln!(input, "{}", tool_call(id, PANIC_TOOL, json!({}))).unwrap();
    }
    let mut answered = [false; PANICS];
    for _ in 0..PANICS {
        let reply = replies.recv_timeout(REPLY_LIMIT).unwrap();
        assert_names_the_tool(&reply);
        answered[reply["id"].as_u64().unwrap() as usize] = true;
    }
    assert!(answered.iter().all(|answered| *answered));

    // 2. 정상 호출
    let query = json!({ "path": ":memory:", "sql": "SELECT 41 + 1 AS answer" });
    writeln!(input, "{}", tool_call(PANICS, "run-sqlite-sql", query)).unwrap();
    let reply = replies.recv_timeout(REPLY_LIMIT).unwrap();
    assert!(reply["result"].to_string().contains("42"), "{reply}");

    // 3. 남은 실행 자리 없이 즉시 종료
    drop(input);
    let closed = Instant::now();
    while server.try_wait().unwrap().is_none() {
        let waited = closed.elapsed();
        if waited > Duration::from_millis(900) {
            server.kill().unwrap();
        }
        assert!(waited < REPLY_LIMIT, "server did not end");
        thread::sleep(Duration::from_millis(5));
    }
    assert!(server.wait().unwrap().success());
}
// abort면 catch_unwind가 무력해 응답 없이 종료
#[test]
fn release_profile_unwinds() {
    let manifest = include_str!("../../../Cargo.toml");
    let release = manifest.split("[profile.release]").nth(1).unwrap();
    let release = release.split("\n[").next().unwrap();
    assert!(!release.contains("\"abort\""), "{release}");
}

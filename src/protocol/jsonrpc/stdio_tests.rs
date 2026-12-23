//! stdio_tests.rs
//! protocol::jsonrpc::stdio_tests
//!
//! Tests that run the stdio server in a child process (this test executable) and check its exit, batches, and memory.
//!

use super::server::{InFlight, drain_running_calls, run};
use crate::core::call::budget::stopwatch::{Lap, Stopwatch};
use crate::core::cancel::register_request;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, Command, Stdio};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const REPLY_LIMIT: Duration = Duration::from_secs(60);
// 끝나지 않는 서버와 구분되는 상한
const EXIT_CEILING: Duration = Duration::from_secs(20);
// 유예 시간을 넘겨 실행 중 호출을 취소한 종료의 표시
const CANCEL_NOTICE: &str = "stdin closed, cancelling running calls";
// 자식 시험에 넘기는 쓰기 도구 이름과 결과 파일
const DRAIN_TOOL_ENV: &str = "RFM_DRAIN_TOOL";
const DRAIN_FILE_ENV: &str = "RFM_DRAIN_FILE";
const ENDLESS_SQL: &str =
    "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT count(*) FROM n";

struct ServerChild {
    process: Child,
    input: Option<ChildStdin>,
    lines: mpsc::Receiver<String>,
    errors: Option<ChildStderr>,
}
impl ServerChild {
    fn spawn() -> Self {
        let mut process = child_test("stdio_server_child")
            .env("RUST_FS_MCP_CONFIG", "none")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (line_tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            input: process.stdin.take(),
            errors: process.stderr.take(),
            process,
            lines,
        }
    }
    fn send(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        let input = self.input.as_mut().unwrap();
        input.write_all(line.as_bytes()).unwrap();
        input.flush().unwrap();
    }
    fn receive(&self) -> Value {
        loop {
            let line = self.lines.recv_timeout(REPLY_LIMIT).unwrap();
            // 시험 하네스 문구가 첫 응답과 같은 줄에 앞서 나온다
            let Some(start) = line.find(['{', '[']) else {
                continue;
            };
            if let Ok(message) = serde_json::from_str(&line[start..]) {
                return message;
            }
        }
    }
    fn ping(&mut self) {
        self.send(&json!({ "jsonrpc": "2.0", "id": "ping", "method": "ping" }));
        assert_eq!(self.receive()["id"], "ping");
    }
    // 종료 시간과 오류 출력
    fn exit_after_eof(&mut self) -> (Lap, String) {
        let watch = Stopwatch::start();
        let give_up_at = Instant::now() + EXIT_CEILING;
        drop(self.input.take());
        while self.process.try_wait().unwrap().is_none() {
            assert!(Instant::now() < give_up_at, "server outlived its client");
            thread::sleep(Duration::from_millis(5));
        }
        let lap = watch.stop();
        let mut errors = String::new();
        let mut pipe = self.errors.take().unwrap();
        pipe.read_to_string(&mut errors).unwrap();
        (lap, errors)
    }
}
impl Drop for ServerChild {
    fn drop(&mut self) {
        self.process.kill().ok();
        self.process.wait().ok();
    }
}
fn child_test(name: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            &format!("protocol::jsonrpc::stdio_tests::{name}"),
        ])
        .args(["--ignored", "--nocapture", "--test-threads=1"]);
    command
}
fn tool_call(id: i64, tool: &str, arguments: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": arguments } })
}
#[test]
#[ignore = "child process of the stdio tests"]
fn stdio_server_child() {
    run().unwrap();
}
#[test]
fn idle_server_exits_at_once_after_eof() {
    let mut server = ServerChild::spawn();
    server.ping();
    let (lap, errors) = server.exit_after_eof();
    // 유예 시간을 소비하지 않음
    assert!(!errors.contains(CANCEL_NOTICE), "{errors}");
    lap.check(lap.took, Duration::from_millis(900), EXIT_CEILING);
}
#[test]
fn running_call_does_not_keep_the_server_alive() {
    let mut server = ServerChild::spawn();
    let arguments = json!({ "path": ":memory:", "sql": ENDLESS_SQL, "timeout_ms": 600_000 });
    server.send(&tool_call(1, "sqlite-query", arguments));
    server.ping();
    let (lap, errors) = server.exit_after_eof();
    assert!(errors.contains(CANCEL_NOTICE), "{errors}");
    lap.check(lap.took, Duration::from_millis(3_000), EXIT_CEILING);
}
#[test]
fn short_call_still_answers_after_eof() {
    let mut server = ServerChild::spawn();
    let arguments = json!({ "path": ":memory:", "sql": "SELECT 41 + 1 AS answer" });
    server.send(&tool_call(1, "sqlite-query", arguments));
    drop(server.input.take());
    assert!(server.receive()["result"].to_string().contains("42"));
}
#[test]
fn batch_call_answers_in_one_line() {
    let mut server = ServerChild::spawn();
    server.send(&json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": "2025-03-26" } }));
    assert_eq!(server.receive()["result"]["protocolVersion"], "2025-03-26");
    let arguments = json!({ "path": ":memory:", "sql": "SELECT 41 + 1 AS answer" });
    server.send(&json!([
        tool_call(1, "sqlite-query", arguments),
        { "jsonrpc": "2.0", "method": "notifications/initialized" },
        { "jsonrpc": "2.0", "id": 2, "method": "ping" },
    ]));
    let replies = server.receive();
    let mut ids: Vec<i64> = replies
        .as_array()
        .unwrap()
        .iter()
        .map(|reply| reply["id"].as_i64().unwrap())
        .collect();
    ids.sort_unstable();
    assert_eq!(ids, [1, 2]);
    assert!(replies.to_string().contains("42"));
}
#[test]
#[ignore = "child process of drain_waits_only_for_file_writers"]
fn drain_child() {
    let tool = std::env::var(DRAIN_TOOL_ENV).unwrap();
    // 유예와 취소 대기(1.7초)보다 긴 작업, 기다리지 않는 도구는 느린 장비에서도 남는 길이
    let work = Duration::from_secs(if tool == "file-write" { 3 } else { 60 });
    let registration = register_request(&json!(1), &tool);
    let target = PathBuf::from(std::env::var_os(DRAIN_FILE_ENV).unwrap());
    let in_flight = Arc::new(InFlight::default());
    in_flight.start_one();
    let job_flight = Arc::clone(&in_flight);
    let worker = thread::spawn(move || {
        thread::sleep(work);
        std::fs::write(target, "complete").unwrap();
        drop(registration);
        job_flight.finish_one();
    });
    drain_running_calls(&in_flight);
    let is_worker_done = worker.is_finished() || in_flight.is_idle();
    // main 의 반환처럼 남은 스레드를 버린다
    std::process::exit(if is_worker_done { 0 } else { 3 });
}
#[test]
fn drain_waits_only_for_file_writers() {
    for (tool, exit_code) in [("file-write", 0), ("fs-search", 3), ("sqlite-query", 3)] {
        let target = std::env::temp_dir().join(format!("rfm-drain-{}-{tool}", std::process::id()));
        let status = child_test("drain_child")
            .env(DRAIN_TOOL_ENV, tool)
            .env(DRAIN_FILE_ENV, &target)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(exit_code), "{tool}");
        assert_eq!(target.exists(), exit_code == 0, "{tool}");
        std::fs::remove_file(target).ok();
    }
}
#[cfg(windows)]
#[test]
fn large_line_memory_is_released() {
    const LINE_BYTES: usize = 120 * 1024 * 1024;
    let mut server = ServerChild::spawn();
    server.ping();
    let before = working_set_kib(server.process.id());
    server.send(&json!({ "jsonrpc": "2.0", "id": "big", "method": "ping", "params": "a".repeat(LINE_BYTES) }));
    assert_eq!(server.receive()["id"], "big");
    server.ping();
    let kept = working_set_kib(server.process.id()).saturating_sub(before);
    assert!(kept < 40 * 1024, "{kept} KiB kept");
}
#[cfg(windows)]
fn working_set_kib(process_id: u32) -> u64 {
    let system_root = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
    let output = Command::new(system_root.join("System32").join("tasklist.exe"))
        .args(["/FO", "CSV", "/NH", "/FI", &format!("PID eq {process_id}")])
        .output()
        .unwrap();
    let row = String::from_utf8_lossy(&output.stdout);
    // 마지막 열 "12,345 K"
    let memory = row.trim().rsplit("\",\"").next().unwrap();
    let digits: String = memory.chars().filter(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

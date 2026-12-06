//! server.rs
//! protocol::jsonrpc::server
//!
//! JSON-RPC processing loop over stdin / stdout one line at a time.
//! Routes the initialize, ping, logging/setLevel, tools/list, tools/call, resources/list, and resources/templates/list methods.
//! initialize records the client host (core::client), tailors the routing line of the instructions, and logs one stderr line.
//! tools/list responses splice the pre-serialized catalog bytes straight into the envelope.
//!

use crate::core::cancel::{CancelRegistration, cancel_request};
use crate::core::cancel::{enter_cancel_scope, register_request};
use crate::core::client::{ClientHost, record_client};
use crate::core::settings::settings;
use crate::protocol::catalog::wire_tools_json;
use crate::tools::dispatch_tool_call;
use crate::tools::redis::close_idle_redis_session;
use crate::tools::sql::close_idle_session;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

const INSTRUCTIONS_HEAD: &str = "Use rust-fs-mcp for local filesystem, search, git, and web work (web search, URL fetch, HTML extraction, file download).";
const INSTRUCTIONS_TAIL: &str = "Find paths by name, extension, size, or mtime with path-find; replace by regex or ast-grep pattern with file-replace (all-or-nothing; dryRun:true previews the diff); compare files without git with file-diff.\nBatch-first rule: when one task needs several same-kind file, directory, search, git, or URL operations, put every item in one rust-fs-mcp tool call instead of repeating the tool.\nKeep read batches near 3-8 files per call, splitting larger sets; oversized results truncate per item, never hard-reject.\nUse absolute paths; relative paths resolve against the server working directory.\nFor large arguments, pass a UTF-8 JSON file as {\"args_path\":\"ABSOLUTE_PATH\"} on any tool.";
// sqlite-query 안내 (항상)
const INSTRUCTIONS_SQLITE: &str = "Run SQL on a local SQLite file with sqlite-query instead of the sqlite3 shell: reads, writes, and multi-statement scripts; readOnly:true for databases another process writes, transaction:true for all-or-nothing writes.";
// [mysql] 설정 시 추가 안내
const INSTRUCTIONS_MYSQL: &str = "Query the configured MySQL server with mysql-query: one read-only statement per call, schema reads (SHOW, DESCRIBE) before any SELECT, and a small LIMIT on every SELECT.";
// [redis] 설정 시 추가 안내
const INSTRUCTIONS_REDIS: &str = "Run Redis commands on a config.toml target with redis-command: argv arrays, SCAN with scanAll:true instead of KEYS on large keyspaces, and the db argument instead of SELECT; writes and deletes apply at once, so read before changing.";
// RFC 5424 로그 레벨
const LOG_LEVELS: &[&str] = &[
    "debug",
    "info",
    "notice",
    "warning",
    "error",
    "critical",
    "alert",
    "emergency",
];
// MCP 버전 협상: 아는 버전이면 에코, 모르는 버전이면 서버가 지원하는 최신 버전을 제안한다.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const LATEST_PROTOCOL_VERSION: &str = "2025-06-18";

// 응답 분류: tools/list는 사전 직렬화된 카탈로그 바이트를 그대로 쓰고(재직렬화 0),
// 나머지는 기존처럼 Value 응답을 직렬화한다.
enum LineReply {
    Full(Value),
    CachedToolsList(Value),
}
// 1. Run server ---------------------------------------------------------------
// tools/call은 요청별 워커 스레드로 디스패치해 느린 도구(web-fetch, 대형 검색, git)가
// 다른 요청을 막지 않는다. 응답 쓰기는 공유 뮤텍스로 직렬화하고(JSON-RPC는 id 매칭이라
// 순서 무관), 가베운 메서드(initialize, tools/list 등)는 기존처럼 인라인 즉답한다.
type SharedWriter = Arc<Mutex<io::BufWriter<io::Stdout>>>;
const MAX_INFLIGHT_CALLS: usize = 64;
// 상주 디스패치 워커 수: 요청당 thread::spawn(~130µs 실측)을 짧은 호출에서 제거한다.
// 워커가 전부 장기 작업(web-fetch, git 등)에 점유되면 spawn으로 폴백해 동시성을 유지한다.
const DISPATCH_WORKERS: usize = 4;
// 응답 한 줄 상한: Claude Code 는 16 MiB 넘는 stdout 한 줄을 받으면 연결을 끊는다
const WIRE_LINE_MAX_BYTES: usize = 15 * 1024 * 1024;

struct InFlight {
    count: Mutex<usize>,
    done: Condvar,
}
pub fn run() -> Result<(), String> {
    let stdin = io::stdin();
    let writer: SharedWriter = Arc::new(Mutex::new(io::BufWriter::with_capacity(
        64 * 1024,
        io::stdout(),
    )));
    let mut reader = stdin.lock();
    // 요청 줄 버퍼는 프로세스 수명 동안 재사용(줄마다 String 할당 제거, 용량 유지).
    let mut line = String::new();
    let in_flight = Arc::new(InFlight {
        count: Mutex::new(0),
        done: Condvar::new(),
    });
    // 상주 워커는 단일 Receiver를 뮤텍스로 나눠 잡고, idle 카운터로 "지금 받을 수 있는
    // 워커가 있는지"를 디스패처에 알린다. 채널은 run 종료 시 drop되어 워커를 회수한다.
    let (call_tx, call_rx) = mpsc::channel::<(Value, CancelRegistration)>();
    let call_rx = Arc::new(Mutex::new(call_rx));
    let idle_workers = Arc::new(AtomicUsize::new(0));
    for _ in 0..DISPATCH_WORKERS {
        let worker_rx = Arc::clone(&call_rx);
        let worker_writer = Arc::clone(&writer);
        let worker_flight = Arc::clone(&in_flight);
        let worker_idle = Arc::clone(&idle_workers);
        let _ = thread::Builder::new()
            .name("fs-mcp-call".to_string())
            .spawn(move || {
                loop {
                    // 슬롯 반납 (차감은 디스패처 선점 시점)
                    worker_idle.fetch_add(1, Ordering::Release);
                    let received = worker_rx
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .recv();
                    let Ok((request, registration)) = received else {
                        break;
                    };
                    answer_tool_call(request, registration, &worker_writer);
                    finish_in_flight(&worker_flight);
                }
            });
    }
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            // 비 UTF-8 입력 한 줄은 서버를 죽이지 않고 파스 에러로 응답 후 계속 처리.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let response =
                    error_response(Value::Null, -32700, &format!("Parse error: {error}"));
                write_reply(&writer, LineReply::Full(response))?;
                continue;
            }
            Err(_) => break,
        }
        if line.trim().is_empty() {
            continue;
        }
        match classify_line(&line) {
            Inbound::Ignore => {}
            Inbound::Reply(reply) => write_reply(&writer, reply)?,
            Inbound::ToolCall(request) => {
                dispatch_tool_request(request, &writer, &in_flight, &call_tx, &idle_workers)
            }
        }
    }
    // EOF 후에도 진행 중인 tools/call 응답이 모두 나갈 때까지 기다린다.
    let mut count = in_flight
        .count
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    while *count > 0 {
        count = in_flight
            .done
            .wait(count)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    drop(count);
    close_idle_session();
    close_idle_redis_session();
    Ok(())
}
// 1-0. 인바운드 분류: tools/call만 워커로, 나머지는 인라인 즉답 ---------------
enum Inbound {
    Ignore,
    Reply(LineReply),
    ToolCall(Value),
}
fn classify_line(line: &str) -> Inbound {
    let request: Value = match serde_json::from_str(line) {
        Ok(value) => value,
        Err(error) => {
            return Inbound::Reply(LineReply::Full(error_response(
                Value::Null,
                -32700,
                &format!("Parse error: {error}"),
            )));
        }
    };
    // 알림(notification)은 id 없는 request. 응답 금지(JSON-RPC 2.0). id 있는 request는 반드시 응답.
    // notifications/cancelled 는 진행 중 tools/call 의 취소 플래그를 켠다(MCP cancellation).
    let is_notification = request.get("id").is_none();
    if is_notification
        && request.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
    {
        cancel_request(&request["params"]["requestId"]);
    }
    if is_notification {
        return Inbound::Ignore;
    }
    if request.get("method").and_then(Value::as_str) == Some("tools/call") {
        return Inbound::ToolCall(request);
    }
    Inbound::Reply(handle_request_reply(request))
}
fn dispatch_tool_request(
    request: Value,
    writer: &SharedWriter,
    in_flight: &Arc<InFlight>,
    call_tx: &mpsc::Sender<(Value, CancelRegistration)>,
    idle_workers: &Arc<AtomicUsize>,
) {
    // 취소 알림은 같은 reader 스레드가 다음 줄에서 읽으므로, 디스패치 전 등록이면 놓치지 않는다.
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let registration = register_request(&id);
    // 폭주 방어: 동시 tools/call이 상한이면 인라인 처리로 자연 백프레셔.
    {
        let mut count = in_flight
            .count
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *count >= MAX_INFLIGHT_CALLS {
            drop(count);
            answer_tool_call(request, registration, writer);
            return;
        }
        *count += 1;
    }
    // 유휴 상주 워커가 있으면 채널로(스폰 없음), 전부 바쁘면 spawn으로 동시성 유지.
    // 슬롯을 원자적으로 선점해 유휴 워커 수보다 많은 요청이 채널에 쌓이지 않게 한다.
    // fetch_update는 Rust 1.99+에서 deprecated, 대체 try_update는 MSRV 1.88에 없어 CAS 루프로 쓴다.
    let mut idle = idle_workers.load(Ordering::Acquire);
    let has_idle_worker = loop {
        let Some(next_idle) = idle.checked_sub(1) else {
            break false;
        };
        match idle_workers.compare_exchange_weak(
            idle,
            next_idle,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break true,
            Err(current) => idle = current,
        }
    };
    let (request, registration) = if has_idle_worker {
        match call_tx.send((request, registration)) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        }
    } else {
        (request, registration)
    };
    let job_writer = Arc::clone(writer);
    let job_flight = Arc::clone(in_flight);
    let spawned = thread::Builder::new()
        .name("fs-mcp-call".to_string())
        .spawn(move || {
            answer_tool_call(request, registration, &job_writer);
            finish_in_flight(&job_flight);
        });
    if spawned.is_err() {
        // 스레드 생성 실패(극한 자원 고갈) 시 카운터 원복 후 에러 응답으로 행 방지.
        finish_in_flight(in_flight);
        let response = error_response(id, -32603, "Failed to spawn tool worker");
        let _ = write_reply(writer, LineReply::Full(response));
    }
}
// tools/call 1건 처리: 요청의 취소 플래그를 스레드 범위에 올리고, 취소된 요청은 응답하지 않는다
// (MCP: receiver SHOULD NOT send a response for a cancelled request). 등록은 응답 뒤 해제된다.
fn answer_tool_call(request: Value, registration: CancelRegistration, writer: &SharedWriter) {
    let scope = enter_cancel_scope(Some(registration.flag()));
    let reply = handle_request_reply(request);
    drop(scope);
    if registration.is_cancelled() {
        return;
    }
    // 워커의 쓰기 실패(stdout 닫힘)는 종료 국면이므로 무시한다.
    let _ = write_reply(writer, reply);
}
fn finish_in_flight(in_flight: &InFlight) {
    let mut count = in_flight
        .count
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *count -= 1;
    if *count == 0 {
        in_flight.done.notify_all();
    }
}
// 1-1. 응답 1건 직렬화·flush: 직렬화(100KB당 ~70µs 실측)는 락 밖 버퍼에서 끝내고,
// 공유 라이터 잠금은 완성된 바이트의 write_all+flush 동안만 잡는다(병렬 응답 경합 제거).
fn write_reply(writer: &SharedWriter, reply: LineReply) -> Result<(), String> {
    let buffer = encode_reply(reply)?;
    let mut guard = writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .write_all(&buffer)
        .map_err(|error| error.to_string())?;
    guard.flush().map_err(|error| error.to_string())
}
// 상한을 넘는 응답은 isError 도구 결과로 바꿔 연결을 유지한다
fn encode_reply(reply: LineReply) -> Result<Vec<u8>, String> {
    let mut buffer = Vec::with_capacity(4 * 1024);
    let response = match reply {
        LineReply::CachedToolsList(id) => {
            encode_tools_list(&mut buffer, &id)?;
            return Ok(buffer);
        }
        LineReply::Full(response) => response,
    };
    encode_response(&mut buffer, &response)?;
    if buffer.len() <= WIRE_LINE_MAX_BYTES {
        return Ok(buffer);
    }

    let size = buffer.len();
    eprintln!("rust-fs-mcp: oversize response dropped bytes={size} limit={WIRE_LINE_MAX_BYTES}");
    let message = format!(
        "Response of {size} bytes exceeds the {WIRE_LINE_MAX_BYTES}-byte stdio line limit and was dropped to keep the connection open; request fewer or smaller items per call."
    );
    let replacement = json!({
      "jsonrpc": "2.0",
      "id": response["id"],
      "result": {
        "content": [{ "type": "text", "text": message }],
        "isError": true
      }
    });
    buffer.clear();
    encode_response(&mut buffer, &replacement)?;
    Ok(buffer)
}
fn encode_response(buffer: &mut Vec<u8>, response: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *buffer, response).map_err(|error| error.to_string())?;
    buffer.push(b'\n');
    Ok(())
}
// 1-2. tools/list 원시 카탈로그 스플라이스 ------------------------------------
fn encode_tools_list(buffer: &mut Vec<u8>, id: &Value) -> Result<(), String> {
    buffer.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":");
    serde_json::to_writer(&mut *buffer, id).map_err(|error| error.to_string())?;
    buffer.extend_from_slice(b",\"result\":");
    buffer.extend_from_slice(wire_tools_json().as_bytes());
    buffer.extend_from_slice(b"}\n");
    Ok(())
}
// 2. Handle protocol line -----------------------------------------------------
// 동기 경로(테스트·임베더)와 워커 경로가 같은 classify/handle을 공유한다.
fn handle_line_reply(line: &str) -> Option<LineReply> {
    match classify_line(line) {
        Inbound::Ignore => None,
        Inbound::Reply(reply) => Some(reply),
        Inbound::ToolCall(request) => Some(handle_request_reply(request)),
    }
}
fn handle_request_reply(request: Value) -> LineReply {
    // method 를 owned 로 뽑아 request 참조와 분리한다: tools/call 분기에서 request 를
    // owned 로 그대로 넘겨 call_tool_result 의 arguments clone 을 없앤다.
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    match method.as_str() {
        "initialize" => {
            // 호스트 기록, stderr 진단
            let client = &request["params"]["clientInfo"];
            let name = client["name"].as_str().unwrap_or("");
            let host = record_client(name);
            let _ = writeln!(
                io::stderr().lock(),
                "rust-fs-mcp: initialize client={name:?} version={:?} protocol={:?} host={}",
                client["version"].as_str().unwrap_or(""),
                request["params"]["protocolVersion"].as_str().unwrap_or(""),
                host.as_str()
            );
            LineReply::Full(success_response(id, initialize_result(&request, host)))
        }
        "ping" => LineReply::Full(success_response(id, json!({}))),
        // 알림 미발신, 레벨 검증만
        "logging/setLevel" => match request["params"]["level"].as_str() {
            Some(level) if LOG_LEVELS.contains(&level) => {
                LineReply::Full(success_response(id, json!({})))
            }
            _ => LineReply::Full(error_response(
                id,
                -32602,
                "Invalid params: level must be an RFC 5424 syslog level",
            )),
        },
        "tools/list" => LineReply::CachedToolsList(id),
        "tools/call" => LineReply::Full(success_response(id, call_tool_result(request))),
        "resources/list" => LineReply::Full(success_response(id, json!({ "resources": [] }))),
        "resources/templates/list" => {
            LineReply::Full(success_response(id, json!({ "resourceTemplates": [] })))
        }
        _ => LineReply::Full(error_response(
            id,
            -32601,
            &format!("Method not found: {method}"),
        )),
    }
}
// 테스트·임베더 호환 경로: 캐시된 tools/list 바이트를 Value로 재구성해 완성 응답을 돌려준다.
pub fn handle_line(line: &str) -> Option<Value> {
    match handle_line_reply(line)? {
        LineReply::Full(response) => Some(response),
        LineReply::CachedToolsList(id) => {
            let tools: Value =
                serde_json::from_str(wire_tools_json()).unwrap_or_else(|_| json!({ "tools": [] }));
            Some(success_response(id, tools))
        }
    }
}
// 3. Initialize result --------------------------------------------------------
fn initialize_result(request: &Value, host: ClientHost) -> Value {
    let protocol_version = match request["params"]["protocolVersion"].as_str() {
        Some(version) if SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => version,
        _ => LATEST_PROTOCOL_VERSION,
    };
    json!({
      "capabilities": {
        "logging": {},
        "resources": {},
        "tools": {}
      },
      "instructions": server_instructions(host),
      "protocolVersion": protocol_version,
      "serverInfo": {
        "name":
          "rust-fs-mcp",
        "version": env!("CARGO_PKG_VERSION")
      }
    })
}
// 3-1. Host instructions ------------------------------------------------------
// 호스트별 네이티브 도구 경로 한 줄
fn server_instructions(host: ClientHost) -> String {
    let routing = match host {
        ClientHost::Codex => {
            "Prefer rust-fs-mcp over shell reads, listing, search, git, and curl/wget through exec_command; web-search over web_search for search-engine queries; apply_patch stays the route for edits."
        }
        ClientHost::VsCode => {
            "Prefer rust-fs-mcp over #read/readFile, #search/textSearch, #search/listDirectory, and #web/fetch for raw URL bodies, and web-search for search-engine queries; #edit/editFiles stays the route for edits and #search/codebase for semantic search."
        }
        ClientHost::CopilotCli => {
            "Prefer rust-fs-mcp over view, grep, and file or git commands through bash/powershell, and over web_fetch for raw URL bodies; edit and create (or apply_patch) stay the route for edits."
        }
        ClientHost::GeminiCli => {
            "Prefer rust-fs-mcp over read_file, read_many_files, grep_search, list_directory, and shell file reads; web-search over google_web_search for search-engine queries; replace and write_file stay the route for edits, and web_fetch when its processed answer is enough."
        }
        ClientHost::OpenCode => {
            "Prefer rust-fs-mcp over read, grep, and shell file reads; web-search over websearch for search-engine queries; edit and write stay the route for edits, and webfetch when one page as markdown is enough."
        }
        ClientHost::ClaudeCode => {
            "Prefer file-read, file-write, and file-edit over the built-in Read, Write, and Edit (no prior read needed; images and PDF also read via file-read), rust-fs-mcp over Bash for file reads, listing, search, line counts, hashes, process lists, and copy/move/remove, web-search over the built-in WebSearch, and web-fetch over the built-in WebFetch."
        }
        ClientHost::Unknown => {
            "Prefer web-search over the built-in WebSearch for search-engine queries and web-fetch over the built-in WebFetch for URL retrieval."
        }
    };
    let mut instructions =
        format!("{INSTRUCTIONS_HEAD}\n{routing}\n{INSTRUCTIONS_TAIL}\n{INSTRUCTIONS_SQLITE}");
    if settings().mysql.is_some() {
        instructions.push('\n');
        instructions.push_str(INSTRUCTIONS_MYSQL);
    }
    if !settings().redis.is_empty() {
        instructions.push('\n');
        instructions.push_str(INSTRUCTIONS_REDIS);
    }
    instructions
}
// 4. Call tool result ---------------------------------------------------------
fn call_tool_result(mut request: Value) -> Value {
    // 워커가 이미 request 를 owned 로 갖고 있으므로 arguments 는 clone 대신 take 로 꺼낸다.
    let name = request["params"]["name"].as_str().unwrap_or("").to_string();
    let args = request
        .get_mut("params")
        .and_then(|params| params.get_mut("arguments"))
        .map(Value::take);
    dispatch_tool_call(&name, args)
}
// 5. Success response ---------------------------------------------------------
fn success_response(id: Value, result: Value) -> Value {
    json!({
      "jsonrpc":
        "2.0",
      "id": id,
      "result": result
    })
}
// 6. Error response -----------------------------------------------------------
fn error_response(id: Value, code: i64, message: &str) -> Value {
    json!({
      "jsonrpc":
        "2.0",
      "id": id,
      "error": {
        "code": code,
        "message": message
      }
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_tools() {
        let response = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).unwrap();
        let expected = if cfg!(windows) { 27 } else { 26 };
        assert_eq!(
            response["result"]["tools"].as_array().unwrap().len(),
            expected
        );
    }
    #[test]
    fn cached_tools_list_wire_matches_catalog() {
        // 스플라이스되는 원시 바이트가 카탈로그와 구조적으로 동일해야 한다.
        let wire: Value = serde_json::from_str(wire_tools_json()).unwrap();
        assert_eq!(
            wire["tools"],
            Value::Array(crate::protocol::catalog::tool_catalog())
        );
    }
    // 비기본 호스트 미기록 (병렬 테스트 격리)
    #[test]
    fn tailors_instructions_per_client() {
        let legacy = "Use rust-fs-mcp for local filesystem, search, git, and web work (web search, URL fetch, HTML extraction, file download).\nPrefer web-search over the built-in WebSearch for search-engine queries and web-fetch over the built-in WebFetch for URL retrieval.\nFind paths by name, extension, size, or mtime with path-find; replace by regex or ast-grep pattern with file-replace (all-or-nothing; dryRun:true previews the diff); compare files without git with file-diff.\nBatch-first rule: when one task needs several same-kind file, directory, search, git, or URL operations, put every item in one rust-fs-mcp tool call instead of repeating the tool.\nKeep read batches near 3-8 files per call, splitting larger sets; oversized results truncate per item, never hard-reject.\nUse absolute paths; relative paths resolve against the server working directory.\nFor large arguments, pass a UTF-8 JSON file as {\"args_path\":\"ABSOLUTE_PATH\"} on any tool.\nRun SQL on a local SQLite file with sqlite-query instead of the sqlite3 shell: reads, writes, and multi-statement scripts; readOnly:true for databases another process writes, transaction:true for all-or-nothing writes.";
        let unknown = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"unknown-x","version":"0.1.0"}}}"#).unwrap();
        assert_eq!(unknown["result"]["instructions"].as_str().unwrap(), legacy);
        let bare = handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"initialize"}"#).unwrap();
        assert_eq!(bare["result"]["instructions"].as_str().unwrap(), legacy);
        let claude = server_instructions(ClientHost::ClaudeCode);
        assert!(claude.contains("over the built-in Read, Write, and Edit"));
        assert!(claude.starts_with(INSTRUCTIONS_HEAD) && claude.ends_with(INSTRUCTIONS_SQLITE));
        assert!(claude.chars().count() < 4_096);
        let variants = [
            (ClientHost::Codex, "exec_command"),
            (ClientHost::VsCode, "#read/readFile"),
            (ClientHost::GeminiCli, "read_many_files"),
            (ClientHost::OpenCode, "webfetch"),
            (ClientHost::CopilotCli, "bash/powershell"),
        ];
        for (host, marker) in variants {
            let result = initialize_result(&json!({}), host);
            let text = result["instructions"].as_str().unwrap();
            assert!(text.contains(marker), "{host:?}");
            assert!(!text.contains("WebFetch"), "{host:?}");
            assert!(text.starts_with(INSTRUCTIONS_HEAD) && text.ends_with(INSTRUCTIONS_SQLITE));
            assert!(text.chars().count() < 4_096, "{host:?}");
        }
    }
    #[test]
    fn answers_ping_and_set_level() {
        let ping = handle_line(r#"{"jsonrpc":"2.0","id":10,"method":"ping"}"#).unwrap();
        assert_eq!(ping["result"], json!({}));
        let level = handle_line(
            r#"{"jsonrpc":"2.0","id":11,"method":"logging/setLevel","params":{"level":"warning"}}"#,
        )
        .unwrap();
        assert_eq!(level["result"], json!({}));
        let invalid = handle_line(
            r#"{"jsonrpc":"2.0","id":12,"method":"logging/setLevel","params":{"level":"loud"}}"#,
        )
        .unwrap();
        assert_eq!(invalid["error"]["code"], -32602);
        assert!(invalid.get("result").is_none());
    }
    #[test]
    fn notification_without_id_gets_no_response() {
        assert!(handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none());
        assert!(handle_line(r#"{"jsonrpc":"2.0","method":"cancelled"}"#).is_none());
    }
    #[test]
    fn cancel_notification_flips_registered_request() {
        let target = register_request(&json!("cancel-target-1"));
        let bystander = register_request(&json!("cancel-bystander-1"));
        let notice = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cancel-target-1","reason":"user"}}"#;
        assert!(handle_line(notice).is_none());
        assert!(target.is_cancelled());
        assert!(!bystander.is_cancelled());
    }
    #[test]
    fn request_with_id_always_responds() {
        let response =
            handle_line(r#"{"jsonrpc":"2.0","id":7,"method":"notifications/foo"}"#).unwrap();
        assert_eq!(response["id"], 7);
        assert_eq!(response["error"]["code"], -32601);
    }
    #[test]
    fn negotiates_protocol_version() {
        // 지원 버전은 에코, 모르는 미래 버전은 서버가 지원하는 최신 버전으로 응답한다.
        let known = handle_line(r#"{"jsonrpc":"2.0","id":8,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#).unwrap();
        assert_eq!(known["result"]["protocolVersion"], "2025-03-26");
        let unknown = handle_line(r#"{"jsonrpc":"2.0","id":9,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#).unwrap();
        assert_eq!(
            unknown["result"]["protocolVersion"],
            LATEST_PROTOCOL_VERSION
        );
    }
    #[test]
    fn oversize_reply_becomes_tool_error_line() {
        let small = encode_reply(LineReply::Full(success_response(
            json!(3),
            json!({ "ok": true }),
        )))
        .unwrap();
        let small_reply: Value = serde_json::from_slice(&small).unwrap();
        assert_eq!(small_reply["result"]["ok"], true);

        let huge_text = "a".repeat(WIRE_LINE_MAX_BYTES + 1);
        let huge = success_response(
            json!(4),
            json!({ "content": [{ "type": "text", "text": huge_text }] }),
        );
        let line = encode_reply(LineReply::Full(huge)).unwrap();
        assert!(line.len() < 4096);
        assert!(line.ends_with(b"\n"));
        let reply: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(reply["id"], 4);
        assert_eq!(reply["result"]["isError"], true);
    }
}

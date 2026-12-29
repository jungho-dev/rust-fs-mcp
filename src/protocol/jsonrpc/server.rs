//! server.rs
//! protocol::jsonrpc::server
//!
//! JSON-RPC processing loop over stdin / stdout one line at a time.
//! Routes the initialize, ping, logging/setLevel, tools/list, tools/call, resources/list, and resources/templates/list methods.
//! initialize records the client host (core::client), sends no instructions, and logs one stderr line.
//! Batch arrays are answered only after negotiating 2025-03-26; other invalid messages get -32600.
//! Past the limit of running calls, further calls wait in a bounded queue while the reader keeps reading cancels and the end of input.
//! After stdin closes, running calls get a grace period, then a cancel; only calls that write files are waited out.
//! tools/list responses splice the pre-serialized catalog bytes straight into the envelope.
//!

use crate::core::cancel::{CancelRegistration, active_tools, cancel_active_requests};
use crate::core::cancel::{cancel_request, enter_cancel_scope, register_request};
use crate::core::client::{ClientHost, current_client_host, record_client};
use crate::protocol::catalog::{tool_catalog, wire_tools_json};
use crate::tools::dispatch_tool_call;
use crate::tools::redis::close_idle_redis_session;
use crate::tools::sql::close_idle_session;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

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
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2024-11-05", "2025-03-26", "2025-06-18", "2025-11-25"];
const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
// 배열 수신이 필수인 유일한 버전 (2025-06-18 에서 제거)
const BATCH_PROTOCOL_VERSION: &str = "2025-03-26";

// 응답 분류: tools/list는 사전 직렬화된 카탈로그 바이트를 그대로 쓰고(재직렬화 0),
// 나머지는 기존처럼 Value 응답을 직렬화한다.
enum LineReply {
    Full(Value),
    CachedToolsList(Value),
}
impl LineReply {
    fn into_value(self) -> Value {
        match self {
            Self::Full(response) => response,
            Self::CachedToolsList(id) => {
                let tools: Value = serde_json::from_str(wire_tools_json())
                    .unwrap_or_else(|_| json!({ "tools": [] }));
                success_response(id, tools)
            }
        }
    }
}
// 1. Run server ---------------------------------------------------------------
// tools/call은 요청별 워커 스레드로 디스패치해 느린 도구(fetch-page-text, 대형 검색, git)가
// 다른 요청을 막지 않는다. 응답 쓰기는 공유 뮤텍스로 직렬화하고(JSON-RPC는 id 매칭이라
// 순서 무관), 가베운 메서드(initialize, tools/list 등)는 기존처럼 인라인 즉답한다.
type SharedWriter = Arc<Mutex<io::BufWriter<io::Stdout>>>;
const MAX_INFLIGHT_CALLS: usize = 64;
// 실행 자리를 기다리는 호출 상한 (넘으면 바로 거절)
const MAX_WAITING_CALLS: usize = 256;
const MAX_WAITING_BYTES: usize = 64 * 1024 * 1024;
const SERVER_BUSY: i64 = -32000;
// 상주 디스패치 워커 수: 요청당 thread::spawn(~130µs 실측)을 짧은 호출에서 제거한다.
// 워커가 전부 장기 작업(fetch-page-text, git 등)에 점유되면 spawn으로 폴백해 동시성을 유지한다.
const DISPATCH_WORKERS: usize = 4;
// 응답 한 줄 상한: Claude Code 는 16 MiB 넘는 stdout 한 줄을 받으면 연결을 끊는다
const WIRE_LINE_MAX_BYTES: usize = 15 * 1024 * 1024;
// 재사용할 요청 줄 버퍼 용량 상한
const LINE_BUFFER_KEEP_BYTES: usize = 1024 * 1024;
// stdin 종료 뒤 유예와 취소 대기: 합계는 MCP SDK 강제 종료 시점(2초) 미만
const EOF_GRACE: Duration = Duration::from_millis(1_000);
// Claude Code 는 Windows 에서 stdin 을 닫고 300ms 뒤 강제 종료
const CLAUDE_EOF_GRACE: Duration = Duration::from_millis(100);
const CANCEL_WAIT: Duration = Duration::from_millis(700);
const WRITE_POLL: Duration = Duration::from_millis(20);
// 쓰기 도구 중 도중 종료에도 기존 데이터가 남는 것 (저널, 서버 측 실행, 임시 파일)
const EXIT_SAFE_TOOLS: [&str; 3] = [
    "run-sqlite-sql",
    "run-redis-command",
    "download-url-to-file",
];

#[derive(Default)]
pub(super) struct InFlight {
    slots: Mutex<CallSlots>,
    done: Condvar,
}
#[derive(Default)]
struct CallSlots {
    running: usize,
    // running 이 상한일 때만 채워지는 대기열
    waiting: VecDeque<ToolJob>,
    waiting_bytes: usize,
}
// 실행 자리 요청 결과
enum Admission {
    Run(ToolJob),
    Queued,
    Refused(ToolJob),
}
impl InFlight {
    #[cfg(test)]
    pub(super) fn start_one(&self) {
        self.lock_slots().running += 1;
    }
    #[cfg(test)]
    pub(super) fn is_idle(&self) -> bool {
        self.lock_slots().running == 0
    }
    fn lock_slots(&self) -> MutexGuard<'_, CallSlots> {
        self.slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    fn admit(&self, job: ToolJob) -> Admission {
        let mut slots = self.lock_slots();
        if slots.running < MAX_INFLIGHT_CALLS {
            slots.running += 1;
            return Admission::Run(job);
        }
        // 큰 요청 하나는 빈 대기열에 허용
        let has_room = slots.waiting.is_empty()
            || (slots.waiting.len() < MAX_WAITING_CALLS
                && slots.waiting_bytes + job.bytes <= MAX_WAITING_BYTES);
        if !has_room {
            return Admission::Refused(job);
        }
        slots.waiting_bytes += job.bytes;
        slots.waiting.push_back(job);
        Admission::Queued
    }
    // 끝난 호출의 자리를 다음 대기 호출에 넘기거나 반납
    pub(super) fn finish_one(&self) -> Option<ToolJob> {
        let mut slots = self.lock_slots();
        if let Some(job) = slots.waiting.pop_front() {
            slots.waiting_bytes -= job.bytes;
            return Some(job);
        }
        slots.running -= 1;
        if slots.running == 0 {
            self.done.notify_all();
        }
        None
    }
    // 취소된 대기 호출 제거 (배열 응답을 쓸 수 있는 drop 은 잠금 밖)
    fn drop_cancelled(&self) {
        let mut slots = self.lock_slots();
        let (cancelled, waiting): (VecDeque<_>, VecDeque<_>) = std::mem::take(&mut slots.waiting)
            .into_iter()
            .partition(|job| job.registration.is_cancelled());
        slots.waiting_bytes = waiting.iter().map(|job| job.bytes).sum();
        slots.waiting = waiting;
        drop(slots);
        drop(cancelled);
    }
}
// 배열 요청 1건의 응답 모음: 마지막 소유자가 놓을 때 한 줄로 내보낸다
struct BatchReplies {
    writer: SharedWriter,
    replies: Mutex<Vec<Value>>,
}
impl BatchReplies {
    fn push_reply(&self, reply: LineReply) {
        self.replies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(reply.into_value());
    }
}
impl Drop for BatchReplies {
    fn drop(&mut self) {
        let replies = std::mem::take(
            self.replies
                .get_mut()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        // 알림뿐이거나 전부 취소된 배열은 무응답
        if !replies.is_empty() {
            // 쓰기 실패(stdout 닫힘)는 종료 국면
            let _ = write_reply(&self.writer, LineReply::Full(Value::Array(replies)));
        }
    }
}
pub(super) struct ToolJob {
    request: Value,
    // 요청 줄에서 차지한 크기
    bytes: usize,
    registration: CancelRegistration,
    // 배열 원소인 경우
    batch: Option<Arc<BatchReplies>>,
}
impl ToolJob {
    // 취소 알림은 같은 reader 스레드가 다음 줄에서 읽으므로, 디스패치 전 등록이면 놓치지 않는다
    fn register(request: Value, bytes: usize, batch: Option<Arc<BatchReplies>>) -> Self {
        let id = request.get("id").unwrap_or(&Value::Null);
        let tool = request["params"]["name"].as_str().unwrap_or("");
        let registration = register_request(id, tool);
        Self {
            request,
            bytes,
            registration,
            batch,
        }
    }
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
    let in_flight = Arc::new(InFlight::default());
    // 상주 워커는 단일 Receiver를 뮤텍스로 나눠 잡고, idle 카운터로 "지금 받을 수 있는
    // 워커가 있는지"를 디스패처에 알린다. 채널은 run 종료 시 drop되어 워커를 회수한다.
    let (call_tx, call_rx) = mpsc::channel::<ToolJob>();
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
                    let Ok(job) = received else {
                        break;
                    };
                    answer_calls(job, &worker_writer, &worker_flight);
                }
            });
    }
    let mut session = ProtocolSession::default();
    // 쓰기 실패(stdout 닫힘)도 stdin 종료와 같은 마무리를 거친다
    let outcome = loop {
        if line.capacity() > LINE_BUFFER_KEEP_BYTES {
            line = String::new();
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            // 비 UTF-8 입력 한 줄은 서버를 죽이지 않고 파스 에러로 응답 후 계속 처리.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                let response =
                    error_response(Value::Null, -32700, &format!("Parse error: {error}"));
                if let Err(error) = write_reply(&writer, LineReply::Full(response)) {
                    break Err(error);
                }
                continue;
            }
            Err(_) => break Ok(()),
        }
        if line.trim().is_empty() {
            continue;
        }
        let written = match session.classify_line(&line) {
            Inbound::Ignore => Ok(()),
            Inbound::Cancel => {
                in_flight.drop_cancelled();
                Ok(())
            }
            Inbound::Reply(reply) => write_reply(&writer, reply),
            Inbound::ToolCall(request) => {
                let job = ToolJob::register(request, line.len(), None);
                dispatch_tool_job(job, &writer, &in_flight, &call_tx, &idle_workers);
                Ok(())
            }
            Inbound::Batch(messages) => {
                let batch = Arc::new(BatchReplies {
                    writer: Arc::clone(&writer),
                    replies: Mutex::new(Vec::new()),
                });
                let member_bytes = line.len() / messages.len().max(1);
                for message in messages {
                    match classify_batch_member(message) {
                        Inbound::Reply(reply) => batch.push_reply(reply),
                        Inbound::ToolCall(request) => {
                            let batch = Some(Arc::clone(&batch));
                            let job = ToolJob::register(request, member_bytes, batch);
                            dispatch_tool_job(job, &writer, &in_flight, &call_tx, &idle_workers);
                        }
                        Inbound::Cancel => in_flight.drop_cancelled(),
                        Inbound::Ignore | Inbound::Batch(_) => {}
                    }
                }
                Ok(())
            }
        };
        if let Err(error) = written {
            break Err(error);
        }
    };
    drain_running_calls(&in_flight);
    close_idle_session();
    close_idle_redis_session();
    outcome
}
// 1-0. stdin 종료 뒤 마무리: 유예, 전체 취소, 파일 쓰기 도구만 완료 대기 ------
pub(super) fn drain_running_calls(in_flight: &InFlight) {
    let is_drained = |limit: Duration| {
        let (slots, _) = in_flight
            .done
            .wait_timeout_while(in_flight.lock_slots(), limit, |slots| slots.running > 0)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slots.running == 0
    };
    let grace = match current_client_host() {
        ClientHost::ClaudeCode if cfg!(windows) => CLAUDE_EOF_GRACE,
        _ => EOF_GRACE,
    };
    if is_drained(grace) {
        return;
    }
    let _ = writeln!(
        io::stderr().lock(),
        "rust-fs-mcp: stdin closed, cancelling running calls: {}",
        active_tools().join(", ")
    );
    cancel_active_requests();
    // 시작 전 쓰기 도구는 완료를 기다리지 않음
    in_flight.drop_cancelled();
    if is_drained(CANCEL_WAIT) {
        return;
    }
    // 반쯤 쓴 파일 방지 (읽기 도구와 도중 종료가 안전한 쓰기 도구 제외)
    let catalog = tool_catalog();
    let is_writer = |name: &String| {
        !EXIT_SAFE_TOOLS.contains(&name.as_str())
            && catalog.iter().any(|tool| {
                tool["name"] == name.as_str() && tool["annotations"]["readOnlyHint"] == false
            })
    };
    while active_tools().iter().any(is_writer) && !is_drained(WRITE_POLL) {}
}
// 1-1. 인바운드 분류: tools/call만 워커로, 나머지는 인라인 즉답 ---------------
enum Inbound {
    Ignore,
    // 취소 플래그 반영 완료
    Cancel,
    Reply(LineReply),
    ToolCall(Value),
    Batch(Vec<Value>),
}
// 해석하지 못한 요청의 id
#[derive(Deserialize)]
struct MessageHead {
    id: Value,
}
#[derive(Default)]
struct ProtocolSession {
    // initialize 에서 배열 지원 버전을 협상한 경우
    accepts_batches: bool,
}
impl ProtocolSession {
    fn classify_line(&mut self, line: &str) -> Inbound {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(error) => {
                // 요청과 짝지을 id 복구
                let id = match serde_json::from_str(line) {
                    Ok(MessageHead { id }) if id.is_string() || id.is_number() => id,
                    _ => Value::Null,
                };
                let hint = if error.to_string().contains("hex escape") {
                    "; a \\u escape holds half of a surrogate pair, so send the whole character"
                } else {
                    ""
                };
                let message = format!("Parse error: {error}{hint}; nothing ran");
                return Inbound::Reply(LineReply::Full(error_response(id, -32700, &message)));
            }
        };
        match message {
            Value::Array(messages) if self.accepts_batches && !messages.is_empty() => {
                Inbound::Batch(messages)
            }
            Value::Array(messages) => {
                let reason = if messages.is_empty() {
                    "empty batch".to_string()
                } else {
                    format!("batches need protocol version {BATCH_PROTOCOL_VERSION}")
                };
                refuse_message(Value::Null, &reason)
            }
            request => {
                if request["method"] == "initialize" {
                    self.accepts_batches = negotiate_version(&request) == BATCH_PROTOCOL_VERSION;
                }
                classify_message(request)
            }
        }
    }
}
fn classify_batch_member(message: Value) -> Inbound {
    if message["method"] == "initialize" {
        let id = message.get("id").cloned().unwrap_or(Value::Null);
        return refuse_message(id, "initialize must not be part of a batch");
    }
    classify_message(message)
}
fn refuse_message(id: Value, reason: &str) -> Inbound {
    let message = format!("Invalid Request: {reason}");
    Inbound::Reply(LineReply::Full(error_response(id, -32600, &message)))
}
fn classify_message(request: Value) -> Inbound {
    // 형식 검사: 응답 메시지는 무시한다(서버는 요청을 보내지 않고, 오류에 오류로 답하면 순환한다).
    if !request.is_object() {
        return refuse_message(Value::Null, "a message must be an object");
    }
    let id = request.get("id").cloned();
    if matches!(
        id,
        Some(Value::Object(_) | Value::Array(_) | Value::Bool(_))
    ) {
        return refuse_message(Value::Null, "id must be a string or a number");
    }
    let is_response = request.get("result").is_some() || request.get("error").is_some();
    if request.get("method").is_none() && is_response {
        return Inbound::Ignore;
    }
    if !request["method"].is_string() {
        return refuse_message(id.unwrap_or(Value::Null), "method must be a string");
    }
    // 알림(notification)은 id 없는 request. 응답 금지(JSON-RPC 2.0). id 있는 request는 반드시 응답.
    // notifications/cancelled 는 진행 중 tools/call 의 취소 플래그를 켠다(MCP cancellation).
    let is_notification = request.get("id").is_none();
    if is_notification
        && request.get("method").and_then(Value::as_str) == Some("notifications/cancelled")
    {
        cancel_request(&request["params"]["requestId"]);
        return Inbound::Cancel;
    }
    if is_notification {
        return Inbound::Ignore;
    }
    if request.get("method").and_then(Value::as_str) == Some("tools/call") {
        return Inbound::ToolCall(request);
    }
    Inbound::Reply(handle_request_reply(request))
}
fn dispatch_tool_job(
    job: ToolJob,
    writer: &SharedWriter,
    in_flight: &Arc<InFlight>,
    call_tx: &mpsc::Sender<ToolJob>,
    idle_workers: &Arc<AtomicUsize>,
) {
    // 상한이면 대기열로 보내 reader 가 취소와 입력 종료를 계속 읽는다
    let job = match in_flight.admit(job) {
        Admission::Run(job) => job,
        Admission::Queued => return,
        Admission::Refused(job) => {
            let id = job.request.get("id").cloned().unwrap_or(Value::Null);
            let message = format!(
                "Server busy: {MAX_INFLIGHT_CALLS} calls are running and the waiting queue is full; retry after some calls finish"
            );
            let reply = LineReply::Full(error_response(id, SERVER_BUSY, &message));
            deliver_reply(reply, job.batch.as_deref(), writer);
            return;
        }
    };
    // 유휴 상주 워커가 있으면 채널로(스폰 없음), 전부 바쁘면 spawn으로 동시성 유지.
    // 슬롯을 원자적으로 선점해 유휴 워커 수보다 많은 요청이 채널에 쌓이지 않게 한다.
    let has_idle_worker = idle_workers
        .try_update(Ordering::AcqRel, Ordering::Acquire, |idle| {
            idle.checked_sub(1)
        })
        .is_ok();
    let job = if has_idle_worker {
        match call_tx.send(job) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        }
    } else {
        job
    };
    let id = job.request.get("id").cloned().unwrap_or(Value::Null);
    let batch = job.batch.clone();
    let job_writer = Arc::clone(writer);
    let job_flight = Arc::clone(in_flight);
    let spawned = thread::Builder::new()
        .name("fs-mcp-call".to_string())
        .spawn(move || {
            answer_calls(job, &job_writer, &job_flight);
        });
    if spawned.is_err() {
        // 스레드 생성 실패(극한 자원 고갈) 시 자리 반납 후 에러 응답으로 행 방지.
        // 대기열은 이 reader 만 채우고 자리가 있으면 비어 있어 이어받을 호출이 없음
        drop(in_flight.finish_one());
        let response = error_response(id, -32603, "Failed to spawn tool worker");
        deliver_reply(LineReply::Full(response), batch.as_deref(), writer);
    }
}
// 호출 1건과 그 자리를 이어받은 대기 호출
fn answer_calls(job: ToolJob, writer: &SharedWriter, in_flight: &InFlight) {
    let mut next = Some(job);
    while let Some(job) = next {
        answer_tool_call(job, writer);
        next = in_flight.finish_one();
    }
}
// tools/call 1건 처리: 요청의 취소 플래그를 스레드 범위에 올리고, 취소된 요청은 응답하지 않는다
// (MCP: receiver SHOULD NOT send a response for a cancelled request). 등록은 응답 뒤 해제된다.
fn answer_tool_call(job: ToolJob, writer: &SharedWriter) {
    // 시작 전 취소
    if job.registration.is_cancelled() {
        return;
    }
    let scope = enter_cancel_scope(Some(job.registration.flag()));
    let reply = handle_request_reply(job.request);
    drop(scope);
    if job.registration.is_cancelled() {
        return;
    }
    deliver_reply(reply, job.batch.as_deref(), writer);
}
fn deliver_reply(reply: LineReply, batch: Option<&BatchReplies>, writer: &SharedWriter) {
    match batch {
        Some(batch) => batch.push_reply(reply),
        // 워커의 쓰기 실패(stdout 닫힘)는 종료 국면이므로 무시한다.
        None => drop(write_reply(writer, reply)),
    }
}
// 1-2. 응답 1건 직렬화·flush: 직렬화(100KB당 ~70µs 실측)는 락 밖 버퍼에서 끝내고,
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
    let build_replacement = |id: &Value, size: usize| {
        let message = format!(
            "Response of {size} bytes exceeds the {WIRE_LINE_MAX_BYTES}-byte stdio line limit and was dropped to keep the connection open; request fewer or smaller items per call."
        );
        json!({
          "jsonrpc": "2.0",
          "id": id,
          "result": {
            "content": [{ "type": "text", "text": message }],
            "isError": true
          }
        })
    };
    // 배열은 균등 몫을 넘는 원소만 교체
    let replacement = match response {
        Value::Array(mut replies) => {
            let share = WIRE_LINE_MAX_BYTES / replies.len().max(1);
            for reply in &mut replies {
                if reply.to_string().len() >= share {
                    *reply = build_replacement(&reply["id"], size);
                }
            }
            Value::Array(replies)
        }
        single => build_replacement(&single["id"], size),
    };
    buffer.clear();
    encode_response(&mut buffer, &replacement)?;
    Ok(buffer)
}
fn encode_response(buffer: &mut Vec<u8>, response: &Value) -> Result<(), String> {
    serde_json::to_writer(&mut *buffer, response).map_err(|error| error.to_string())?;
    buffer.push(b'\n');
    Ok(())
}
// 1-3. tools/list 원시 카탈로그 스플라이스 ------------------------------------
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
fn answer_inline(message: Inbound) -> Option<Value> {
    match message {
        Inbound::Ignore | Inbound::Cancel => None,
        Inbound::Reply(reply) => Some(reply.into_value()),
        Inbound::ToolCall(request) => Some(handle_request_reply(request).into_value()),
        Inbound::Batch(messages) => {
            let replies: Vec<Value> = messages
                .into_iter()
                .filter_map(|message| answer_inline(classify_batch_member(message)))
                .collect();
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
    }
}
// panic한 호출도 응답으로 마무리 (panic 문구는 stderr 전용)
fn handle_request_reply(request: Value) -> LineReply {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let subject = match request["params"]["name"].as_str() {
        Some(tool) => format!("Tool {tool}"),
        None => "The request".to_string(),
    };
    catch_unwind(AssertUnwindSafe(|| build_reply(request))).unwrap_or_else(|_| {
        let message = format!(
            "{subject} stopped on an internal error (a panic; details are in the server's stderr). The server is still running. Anything the call changed before that point is not undone, so check it before retrying"
        );
        LineReply::Full(error_response(id, -32603, &message))
    })
}
fn build_reply(request: Value) -> LineReply {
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
            LineReply::Full(success_response(id, initialize_result(&request)))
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
    answer_inline(ProtocolSession::default().classify_line(line))
}
// 3. Initialize result --------------------------------------------------------
fn negotiate_version(request: &Value) -> &str {
    match request["params"]["protocolVersion"].as_str() {
        Some(version) if SUPPORTED_PROTOCOL_VERSIONS.contains(&version) => version,
        _ => LATEST_PROTOCOL_VERSION,
    }
}
fn initialize_result(request: &Value) -> Value {
    json!({
      "capabilities": {
        "tools": {}
      },
      "protocolVersion": negotiate_version(request),
      "serverInfo": {
        "name":
          "rust-fs-mcp",
        "version": env!("CARGO_PKG_VERSION")
      }
    })
}
// 4. Call tool result ---------------------------------------------------------
fn call_tool_result(mut request: Value) -> Value {
    // 워커가 이미 request 를 owned 로 갖고 있으므로 arguments 는 clone 대신 take 로 꺼낸다.
    let name = request["params"]["name"].as_str().unwrap_or("").to_string();
    let args = request
        .get_mut("params")
        .and_then(|params| params.get_mut("arguments"))
        .map(Value::take);
    #[cfg(test)]
    super::panic_tests::panic_on_request(&name);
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
    fn initialize_sends_no_instructions() {
        let named = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","clientInfo":{"name":"unknown-x","version":"0.1.0"}}}"#).unwrap();
        assert!(named["result"].get("instructions").is_none());
        let bare = handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"initialize"}"#).unwrap();
        assert!(bare["result"].get("instructions").is_none());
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
        let target = register_request(&json!("cancel-target-1"), "search-file-contents");
        let bystander = register_request(&json!("cancel-bystander-1"), "search-file-contents");
        let notice = r#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cancel-target-1","reason":"user"}}"#;
        assert!(handle_line(notice).is_none());
        assert!(target.is_cancelled());
        assert!(!bystander.is_cancelled());
    }
    #[test]
    fn malformed_messages_get_invalid_request() {
        for (line, id) in [
            ("42", Value::Null),
            ("\"text\"", Value::Null),
            ("null", Value::Null),
            ("{}", Value::Null),
            ("[]", Value::Null),
            (r#"[{"jsonrpc":"2.0","id":1,"method":"ping"}]"#, Value::Null),
            (r#"{"jsonrpc":"2.0","id":3}"#, json!(3)),
            (r#"{"jsonrpc":"2.0","id":4,"method":7}"#, json!(4)),
            (r#"{"jsonrpc":"2.0","id":{},"method":"ping"}"#, Value::Null),
        ] {
            let response = handle_line(line).unwrap_or_else(|| panic!("no reply to {line}"));
            assert_eq!(response["error"]["code"], -32600, "{line}");
            assert_eq!(response["id"], id, "{line}");
        }
        // 응답 메시지는 무시
        assert!(handle_line(r#"{"jsonrpc":"2.0","id":4,"result":{}}"#).is_none());
        assert!(handle_line(r#"{"jsonrpc":"2.0","error":{"code":1,"message":"x"}}"#).is_none());
    }
    #[test]
    fn batches_follow_the_negotiated_version() {
        let mut session = ProtocolSession::default();
        let batch = r#"[{"jsonrpc":"2.0","id":1,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/initialized"},{"jsonrpc":"2.0","id":2,"method":"tools/list"},5,{"jsonrpc":"2.0","id":6,"method":"initialize"}]"#;
        let initialize = |version: &str| {
            json!({ "jsonrpc": "2.0", "id": 0, "method": "initialize", "params": { "protocolVersion": version } })
                .to_string()
        };
        session.classify_line(&initialize("2025-03-26"));
        let replies = answer_inline(session.classify_line(batch)).unwrap();
        let replies = replies.as_array().unwrap();
        assert_eq!(replies.len(), 4);
        assert_eq!(replies[0]["result"], json!({}));
        assert!(replies[1]["result"]["tools"].is_array());
        assert_eq!(replies[2]["error"]["code"], -32600);
        assert_eq!(replies[3]["error"]["code"], -32600);
        let notices = r#"[{"jsonrpc":"2.0","method":"notifications/initialized"}]"#;
        assert!(answer_inline(session.classify_line(notices)).is_none());
        session.classify_line(&initialize("2025-06-18"));
        let refused = answer_inline(session.classify_line(batch)).unwrap();
        assert_eq!(refused["error"]["code"], -32600);
    }
    #[test]
    fn oversize_batch_replaces_only_the_large_replies() {
        let huge_text = "a".repeat(WIRE_LINE_MAX_BYTES);
        let batch = json!([
            success_response(json!(1), json!({ "ok": true })),
            success_response(json!(2), json!({ "text": huge_text })),
        ]);
        let line = encode_reply(LineReply::Full(batch)).unwrap();
        let replies: Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(replies[0]["result"]["ok"], true);
        assert_eq!(replies[1]["id"], 2);
        assert_eq!(replies[1]["result"]["isError"], true);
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
        for asked in ["2025-11-25", "2099-01-01"] {
            let request = json!({ "jsonrpc": "2.0", "id": 9, "method": "initialize", "params": { "protocolVersion": asked } });
            let reply = handle_line(&request.to_string()).unwrap();
            assert_eq!(reply["result"]["protocolVersion"], "2025-11-25", "{asked}");
        }
    }
    #[test]
    fn declares_only_tools_and_still_answers_the_rest() {
        let named = handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#).unwrap();
        assert_eq!(named["result"]["capabilities"], json!({ "tools": {} }));
        let listed = handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"resources/list"}"#);
        assert_eq!(listed.unwrap()["result"], json!({ "resources": [] }));
    }
    #[test]
    fn unreadable_value_keeps_the_request_id() {
        let deep = format!("{}1{}", "[".repeat(200), "]".repeat(200));
        for value in [r#""\ud83d""#, r#""\udca9 x""#, "1e999", &deep] {
            let line = format!(
                r#"{{"jsonrpc":"2.0","method":"tools/call","params":{{"name":"write-file","arguments":{{"content":{value}}}}},"id":"a7"}}"#
            );
            let reply = handle_line(&line).unwrap();
            assert_eq!(reply["id"], "a7", "{reply}");
            assert_eq!(reply["error"]["code"], -32700, "{reply}");
        }
        // id 를 믿을 수 없는 줄
        for line in [r#"{"id":1,"method":"#, r#"{"id":{},"x":"\ud83d"}"#] {
            assert_eq!(handle_line(line).unwrap()["id"], Value::Null, "{line}");
        }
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

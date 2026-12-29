//! http.rs
//! core::web::http
//!
//! Tokio-free HTTP tier plus sync HTML extraction shared by the web tools and read-whole-files isUrl.
//! Owns the SSRF boundary (per-hop private-address rejection, loopback allowed) and the body-size cap.
//! HTML converters live in core::html (dependency-free) and are re-exported here.
//!

use ::http::{HeaderMap, Uri};
use encoding_rs::{Encoding, ISO_8859_15, UTF_8, WINDOWS_1252};
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
#[cfg(not(windows))]
use ureq::unversioned::transport::DefaultConnector;
use ureq::unversioned::transport::NextTimeout;
#[cfg(windows)]
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers,
    TcpConnector, Transport, TransportAdapter,
};

use super::challenge::{detect_challenge, mark_login_file, mark_login_wall};
use super::dial::{DIALER, DialTerms, HOST_DROPPED, enter_redial_scope, is_redial_scope};
use super::fallback::is_secret_query_key;
use super::host_memory::note_answer;
use crate::core::cancel::current_cancel_flag;
pub use crate::core::html::{
    ReadableDoc, html_links, html_readability, html_to_markdown_at, html_to_text,
};
use crate::core::text::encoding::{decode_bytes, looks_utf16};

pub const DEFAULT_USER_AGENT: &str = concat!(
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) ",
    "AppleWebKit/537.36 (KHTML, like Gecko) ",
    "Chrome/126.0.0.0 Safari/537.36"
);
pub const DEFAULT_ACCEPT: &str = "text/html,application/xhtml+xml,application/xml;q=0.9,application/json;q=0.8,text/plain;q=0.8,*/*;q=0.5";
pub const DEFAULT_ACCEPT_LANGUAGE: &str = "en-US,en;q=0.9";
// Client hints a real Chrome navigation carries. The brand versions must track the User-Agent's
// Chrome major (currently 126) or a strict bot filter treats the header pair as forged.
// Safari and Firefox send none, so only the default User-Agent carries them.
const CLIENT_HINTS: [(&str, &str); 3] = [
    (
        "Sec-Ch-Ua",
        "\"Not/A)Brand\";v=\"8\", \"Chromium\";v=\"126\", \"Google Chrome\";v=\"126\"",
    ),
    ("Sec-Ch-Ua-Mobile", "?0"),
    ("Sec-Ch-Ua-Platform", "\"Windows\""),
];
pub const DEFAULT_TIMEOUT_MS: u64 = 20_000;
// 렌더 응답용 기본 상한 20MB
pub const DEFAULT_MAX_BYTES: u64 = 20_000_000;
pub const DEFAULT_MAX_REDIRECTS: u32 = 5;
// Hard per-fetch memory ceiling: a caller-supplied maxBytes is clamped to this so no single
// request can buffer an unbounded body (an allocation failure ends the process).
pub const MAX_ALLOWED_BYTES: u64 = 200_000_000;
// 응답 전 연결 리셋 재시도 1회 (부작용 GET 보호)
pub(super) const MAX_RESET_RETRIES: u32 = 1;
// 취소·제한 시간 확인 간격
const WATCH_INTERVAL: Duration = Duration::from_millis(50);
// 수신 스레드 자체 종료 여유 (호출자 제한 우선)
const WORKER_GRACE: Duration = Duration::from_millis(500);
const CHUNK_BYTES: usize = 64 * 1024;
// 챌린지 판정용 앞부분, core::web::challenge 본문 상한(256KB)보다 1바이트 크게
const CHALLENGE_HEAD_BYTES: usize = 256 * 1024 + 1;
// HTML은 로그인 판정이 글까지 보므로 더 길게
const HTML_HEAD_BYTES: usize = 4 * 1024 * 1024;
// 문서 내 charset 선언 탐색 상한
const CHARSET_SCAN_BYTES: usize = 256 * 1024;

// 1. Fetch options / result ---------------------------------------------------
#[derive(Clone, Debug)]
pub struct FetchOptions {
    pub timeout_ms: u64,
    pub max_bytes: u64,
    pub max_redirects: u32,
    pub user_agent: String,
}
impl Default for FetchOptions {
    fn default() -> Self {
        Self {
            timeout_ms: DEFAULT_TIMEOUT_MS,
            max_bytes: DEFAULT_MAX_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_string(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct FetchedPage {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub final_url: String,
    // 봇 차단 판정 (core::web::challenge 벤더 라벨)
    pub challenge: Option<&'static str>,
}
impl FetchedPage {
    pub fn is_html(&self) -> bool {
        self.content_type.to_ascii_lowercase().contains("html")
    }
    pub fn body_text(&self) -> String {
        decode_body(&self.content_type, &self.body)
    }
}
#[derive(Clone, Debug)]
pub struct FetchMeta {
    pub status: u16,
    pub content_type: String,
    pub final_url: String,
    pub bytes: u64,
    pub challenge: Option<&'static str>,
    pub(super) head: Vec<u8>,
}
// 2. Call watch and body sink -------------------------------------------------
// 호출 하나의 제한 시간과 취소 플래그
pub struct FetchWatch {
    // 표현 불가 timeoutMs 무기한 (덧셈 panic 방지)
    deadline: Option<Instant>,
    timeout_ms: u64,
    cancel: Option<Arc<AtomicBool>>,
}
impl FetchWatch {
    pub fn start(timeout_ms: u64) -> Self {
        Self {
            deadline: Instant::now().checked_add(Duration::from_millis(timeout_ms)),
            timeout_ms,
            cancel: current_cancel_flag(),
        }
    }
    // 다음 확인까지의 대기 시간, 취소·만료면 오류
    pub(super) fn wait_slice(&self) -> Result<Duration, String> {
        if let Some(flag) = &self.cancel
            && flag.load(Ordering::Relaxed)
        {
            return Err("Fetch cancelled by the client".to_string());
        }
        let Some(deadline) = self.deadline else {
            return Ok(WATCH_INTERVAL);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(timeout_error(self.timeout_ms));
        }
        Ok(remaining.min(WATCH_INTERVAL))
    }
    // 취소·만료까지만 기다리는 수신
    pub fn receive<T>(&self, inbox: &Receiver<T>) -> Result<T, String> {
        loop {
            match inbox.recv_timeout(self.wait_slice()?) {
                Ok(value) => return Ok(value),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Fetch thread ended without a result".to_string());
                }
            }
        }
    }
}
pub(crate) fn timeout_error(timeout_ms: u64) -> String {
    format!(
        "Fetch exceeded total timeout of {timeout_ms}ms before the response was complete (could not establish a connection to the host, or the server or body is too slow); retry with a larger timeoutMs"
    )
}
// 본문 수신부: 상한 검사와 차단 판정용 앞부분 보관
pub(super) struct BodySink<'a> {
    writer: &'a mut dyn io::Write,
    head: Vec<u8>,
    head_limit: usize,
    total: u64,
    max_bytes: u64,
}
impl<'a> BodySink<'a> {
    pub(super) fn open(
        writer: &'a mut dyn io::Write,
        max_bytes: u64,
        headers: &HeaderMap,
    ) -> Result<Self, String> {
        let max_bytes = max_bytes.min(MAX_ALLOWED_BYTES);
        let declared = header_text(headers, "content-length").parse::<u64>().ok();
        if declared.is_some_and(|length| length > max_bytes) {
            return Err(body_limit_error(max_bytes, "body exceeds limit"));
        }
        // transport 가 푼 압축은 헤더도 제거됨
        let coding = header_text(headers, "content-encoding").to_ascii_lowercase();
        if matches!(
            coding.as_str(),
            "gzip" | "br" | "deflate" | "zstd" | "compress"
        ) {
            return Err(format!(
                "Response body uses Content-Encoding {coding}, which this transport cannot decode"
            ));
        }
        let content_type = header_text(headers, "content-type").to_ascii_lowercase();
        let head_limit = if content_type.contains("html") {
            HTML_HEAD_BYTES
        } else {
            CHALLENGE_HEAD_BYTES
        };
        Ok(Self {
            writer,
            head: Vec::new(),
            head_limit,
            total: 0,
            max_bytes,
        })
    }
    pub(super) fn push(&mut self, chunk: &[u8]) -> Result<(), String> {
        let total = self.total.saturating_add(chunk.len() as u64);
        if total > self.max_bytes {
            return Err(body_limit_error(self.max_bytes, "body exceeds limit"));
        }
        let wanted = self.head_limit.saturating_sub(self.head.len());
        self.head
            .extend_from_slice(&chunk[..chunk.len().min(wanted)]);
        self.writer
            .write_all(chunk)
            .map_err(|error| format!("Failed to write response body: {error}"))?;
        self.total = total;
        Ok(())
    }
    pub(super) fn finish(self, status: u16, headers: &HeaderMap, final_url: String) -> FetchMeta {
        FetchMeta {
            status,
            content_type: header_text(headers, "content-type").to_string(),
            final_url,
            bytes: self.total,
            challenge: detect_challenge(status, headers, &self.head),
            head: self.head,
        }
    }
}
fn header_text<'h>(headers: &'h HeaderMap, name: &str) -> &'h str {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .trim()
}
// 3. HTTP fetch with per-hop SSRF guard ---------------------------------------
// wreq transport selection: feature on and [web].transport == "wreq" (default).
#[cfg(feature = "web-wreq")]
fn use_wreq_transport() -> bool {
    crate::core::config::settings::settings()
        .web
        .transport
        .trim()
        .eq_ignore_ascii_case("wreq")
}
// max_redirects is set to 0 on the agent so every 3xx is returned to us; we re-check each hop
// against the SSRF boundary before following, which closes the redirect-to-internal-host vector.
pub fn http_fetch(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchedPage, String> {
    let page = fetch_buffered(url, opts, allow_private)?;
    note_answer(url, &page);
    Ok(page)
}
fn fetch_buffered(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchedPage, String> {
    #[cfg(feature = "web-wreq")]
    if use_wreq_transport() {
        return super::wreq_transport::http_fetch(url, opts, allow_private)
            .map(|page| mark_login_wall(url, page));
    }
    FetchJob {
        url: url.to_string(),
        form: None,
        opts: opts.clone(),
        allow_private,
    }
    .run_buffered()
    .map(|page| mark_login_wall(url, page))
}
// 요청 없이 연결만 확인해 기억, 답이 없었으면 그 사유
pub(super) fn probe_host(url: &str, opts: &FetchOptions) -> Option<String> {
    #[cfg(feature = "web-wreq")]
    if use_wreq_transport() && super::wreq_transport::uses_proxy() {
        return None;
    }
    let (parts, addrs) = resolve_and_check(url, false).ok()?;
    let chosen = DIALER.choose_address(url, &parts, addrs, opts.into());
    chosen.err().filter(|reason| reason.contains(HOST_DROPPED))
}
// Form POST, one hop without redirect follow (search backends answer the POST directly).
// Same SSRF guard, pinned resolver, and body cap as http_fetch.
pub fn http_post_form(
    url: &str,
    form: &str,
    referer: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchedPage, String> {
    #[cfg(feature = "web-wreq")]
    if use_wreq_transport() {
        return super::wreq_transport::http_post_form(url, form, referer, opts, allow_private);
    }
    FetchJob {
        url: url.to_string(),
        form: Some(FormPost {
            body: form.to_string(),
            referer: referer.to_string(),
        }),
        opts: opts.clone(),
        allow_private,
    }
    .run_buffered()
}
// Streaming variant: the body is copied straight into `writer` (bounded by max_bytes) instead
// of buffering the whole payload in memory — download-url-to-file uses this with a temp file.
pub fn http_fetch_to_writer(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    writer: &mut dyn io::Write,
) -> Result<FetchMeta, String> {
    #[cfg(feature = "web-wreq")]
    if use_wreq_transport() {
        return super::wreq_transport::http_fetch_to_writer(url, opts, allow_private, writer)
            .map(|meta| mark_login_file(url, meta));
    }
    FetchJob {
        url: url.to_string(),
        form: None,
        opts: opts.clone(),
        allow_private,
    }
    .run(writer)
    .map(|meta| mark_login_file(url, meta))
}
// DNS·연결·TLS·본문은 수신 스레드가 맡고, 호출 스레드는 시계·취소·저장만 맡는다.
// 버려진 수신 스레드는 저장 대상이 없고 자체 제한으로 끝난다.
struct FetchJob {
    url: String,
    form: Option<FormPost>,
    opts: FetchOptions,
    allow_private: bool,
}
struct FormPost {
    body: String,
    referer: String,
}
enum FetchEvent {
    Head {
        status: u16,
        headers: HeaderMap,
        final_url: String,
    },
    Chunk(Vec<u8>),
    End,
}
impl FetchJob {
    fn run_buffered(self) -> Result<FetchedPage, String> {
        let mut body = Vec::new();
        let meta = self.run(&mut body)?;
        Ok(FetchedPage {
            status: meta.status,
            content_type: meta.content_type,
            body,
            final_url: meta.final_url,
            challenge: meta.challenge,
        })
    }
    fn run(self, writer: &mut dyn io::Write) -> Result<FetchMeta, String> {
        let watch = FetchWatch::start(self.opts.timeout_ms);
        let max_bytes = self.opts.max_bytes;
        let worker_deadline = watch
            .deadline
            .and_then(|deadline| deadline.checked_add(WORKER_GRACE));
        let (events, inbox) = mpsc::sync_channel(4);
        let is_redial = is_redial_scope();
        thread::Builder::new()
            .name("fetch-page-text".to_string())
            .spawn(move || {
                let _redial = enter_redial_scope(is_redial);
                if let Err(error) = self.exchange(worker_deadline, &events) {
                    let _ = events.send(Err(error));
                }
            })
            .map_err(|error| format!("Failed to start the fetch thread: {error}"))?;
        let FetchEvent::Head {
            status,
            headers,
            final_url,
        } = watch.receive(&inbox)??
        else {
            return Err("Fetch ended without a response".to_string());
        };
        let mut sink = BodySink::open(writer, max_bytes, &headers)?;
        while let FetchEvent::Chunk(chunk) = watch.receive(&inbox)?? {
            sink.push(&chunk)?;
        }
        Ok(sink.finish(status, &headers, final_url))
    }
    // 수신 스레드 본체, 받는 쪽이 사라지면 종료
    fn exchange(
        &self,
        deadline: Option<Instant>,
        events: &SyncSender<Result<FetchEvent, String>>,
    ) -> Result<(), String> {
        let (mut response, final_url) = match &self.form {
            Some(form) => (self.post_form(form, deadline)?, self.url.clone()),
            None => fetch_final(&self.url, &self.opts, self.allow_private, deadline)?,
        };
        let head = FetchEvent::Head {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            final_url,
        };
        if events.send(Ok(head)).is_err() {
            return Ok(());
        }
        let mut reader = response.body_mut().as_reader();
        let mut buffer = vec![0u8; CHUNK_BYTES];
        loop {
            let read = reader.read(&mut buffer).map_err(|error| {
                body_limit_error(
                    self.opts.max_bytes.min(MAX_ALLOWED_BYTES),
                    &error.to_string(),
                )
            })?;
            let event = match read {
                0 => FetchEvent::End,
                _ => FetchEvent::Chunk(buffer[..read].to_vec()),
            };
            if events.send(Ok(event)).is_err() || read == 0 {
                return Ok(());
            }
        }
    }
    fn post_form(
        &self,
        form: &FormPost,
        deadline: Option<Instant>,
    ) -> Result<ureq::http::Response<ureq::Body>, String> {
        let (parts, addrs) = resolve_and_check(&self.url, self.allow_private)?;
        let addrs = DIALER.choose_address(&self.url, &parts, addrs, DialTerms::from(&self.opts))?;
        let pin = DIALER.hold_pin(&parts);
        let agent = cached_agent(&agent_cache_key(&parts, &addrs), &addrs);
        let mut request = agent
            .post(&parts.uri)
            .config()
            .timeout_global(remaining_budget(deadline, self.opts.timeout_ms)?)
            .build()
            .header("User-Agent", self.opts.user_agent.as_str())
            .header("Accept", DEFAULT_ACCEPT)
            .header("Accept-Language", DEFAULT_ACCEPT_LANGUAGE)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Referer", form.referer.as_str());
        for (name, value) in client_hints(&self.opts.user_agent) {
            request = request.header(*name, *value);
        }
        let response = request
            .send(form.body.as_str())
            .map_err(|error| classify_hop_error(&self.url, &error))?;
        pin.keep_pin();
        Ok(response)
    }
}
fn client_hints(user_agent: &str) -> &'static [(&'static str, &'static str)] {
    if user_agent == DEFAULT_USER_AGENT {
        &CLIENT_HINTS
    } else {
        &[]
    }
}
// 남은 전체 예산 (redirect 체인·재시도 공용)
pub(super) fn remaining_budget(
    deadline: Option<Instant>,
    timeout_ms: u64,
) -> Result<Option<Duration>, String> {
    let Some(deadline) = deadline else {
        return Ok(None);
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(timeout_error(timeout_ms));
    }
    Ok(Some(remaining))
}
// 공통 redirect 루프: 전체 체인에 하나의 wall-clock 예산을 적용한다.
fn fetch_final(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    deadline: Option<Instant>,
) -> Result<(ureq::http::Response<ureq::Body>, String), String> {
    let mut current = url.trim().to_string();
    let mut redirects = 0u32;
    let mut scope = LoopbackScope::default();
    loop {
        let response = fetch_hop(&current, opts, allow_private, deadline, &mut scope)?;
        let Some(target) =
            redirect_target(&current, response.status().as_u16(), response.headers())
        else {
            return Ok((response, current));
        };
        if redirects >= opts.max_redirects {
            return Err(format!(
                "Too many HTTP redirects (> {})",
                opts.max_redirects
            ));
        }
        current = target;
        redirects += 1;
    }
}
// Location 의 비ASCII 바이트는 브라우저처럼 %XX 로 바꿔 따라간다.
pub(super) fn redirect_target(current: &str, status: u16, headers: &HeaderMap) -> Option<String> {
    if !(300..400).contains(&status) || status == 304 {
        return None;
    }
    let mut location = String::new();
    for &byte in headers.get("location")?.as_bytes() {
        if byte.is_ascii() {
            location.push(byte as char);
        } else {
            location.push_str(&format!("%{byte:02X}"));
        }
    }
    Some(resolve_url(current, &location))
}
fn fetch_hop(
    current: &str,
    opts: &FetchOptions,
    allow_private: bool,
    deadline: Option<Instant>,
    scope: &mut LoopbackScope,
) -> Result<ureq::http::Response<ureq::Body>, String> {
    let (parts, addrs) = resolve_and_check(current, allow_private)?;
    scope.admit(&parts.host, &addrs)?;
    let addrs = DIALER.choose_address(current, &parts, addrs, opts.into())?;
    let pin = DIALER.hold_pin(&parts);
    // Agent는 (scheme|host:port|검증된 IP set) 키로 캐시되어 연결·TLS 세션을 재사용한다
    // (go-fs-mcp transportFor 대응). DNS 응답이 바뀌면 키가 바뀌어 새 Agent를 받는다.
    // timeout은 요청 단위 config로 주입하므로 캐시된 Agent와 무관하다.
    // 검증된 주소는 Agent의 resolver에 그대로 고정되므로 연결이 DNS를 다시 조회하지
    // 않는다(검증-연결 사이 DNS 리바인딩 차단).
    let agent = cached_agent(&agent_cache_key(&parts, &addrs), &addrs);
    let mut resets = 0u32;
    loop {
        // Send the header set a real Chrome navigation carries. Servers that gate on
        // Sec-Fetch-* / client-hint presence (a common 403 bot filter) accept the request;
        // ureq adds Host and, through its gzip feature, Accept-Encoding on its own.
        let mut request = agent
            .get(&parts.uri)
            .config()
            .timeout_global(remaining_budget(deadline, opts.timeout_ms)?)
            .build()
            .header("User-Agent", opts.user_agent.as_str())
            .header("Accept", DEFAULT_ACCEPT)
            .header("Accept-Language", DEFAULT_ACCEPT_LANGUAGE)
            .header("Upgrade-Insecure-Requests", "1")
            .header("Sec-Fetch-Dest", "document")
            .header("Sec-Fetch-Mode", "navigate")
            .header("Sec-Fetch-Site", "none")
            .header("Sec-Fetch-User", "?1");
        for (name, value) in client_hints(&opts.user_agent) {
            request = request.header(*name, *value);
        }

        // 응답 전 리셋 GET 재시도
        match request.call() {
            Err(ureq::Error::Io(error)) if error.kind() == io::ErrorKind::ConnectionReset => {
                if resets < MAX_RESET_RETRIES {
                    resets += 1;
                    continue;
                }
                return Err(format!(
                    "HTTP request to {} failed: {} (connection reset before any response on both attempts; the GET was retried once)",
                    sanitize_detail(current),
                    sanitize_detail(&error.to_string())
                ));
            }
            Err(error) => return Err(classify_hop_error(current, &error)),
            Ok(response) => {
                pin.keep_pin();
                return Ok(response);
            }
        }
    }
}
// Separate a connection-level failure (firewall, offline host, DNS) from a response-level one so
// the caller can tell "the request never reached the server" from "the server answered".
fn classify_hop_error(url: &str, error: &ureq::Error) -> String {
    classify_detail(url, &error.to_string(), false)
}
// 오류 문구 속 URL 비밀값 가림
pub fn sanitize_detail(detail: &str) -> String {
    mask_query_secrets(&mask_userinfo(detail))
}
fn mask_query_secrets(detail: &str) -> String {
    let mut out = String::with_capacity(detail.len());
    let mut rest = detail;
    while let Some(index) = rest.find(['?', '&', '#']) {
        let (before, tail) = rest.split_at(index + 1);
        out.push_str(before);
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '&' | '#' | '"' | '<' | '>'))
            .unwrap_or(tail.len());
        let (pair, after) = tail.split_at(end);
        let secret_name = pair
            .split_once('=')
            .map(|(name, _)| name)
            .filter(|name| is_secret_query_key(name));
        rest = match secret_name {
            Some(name) => {
                out.push_str(&format!("{name}=***"));
                after
            }
            None => tail,
        };
    }
    out.push_str(rest);
    out
}
fn mask_userinfo(detail: &str) -> String {
    let mut out = String::with_capacity(detail.len());
    let mut rest = detail;
    while let Some(index) = rest.find("://") {
        let after = index + 3;
        let tail = &rest[after..];
        let authority_end = tail
            .find(['/', ' ', '?', '#', ')', '"', '\''])
            .unwrap_or(tail.len());
        let authority = &tail[..authority_end];
        if let Some(credential) = authority.rfind('@') {
            out.push_str(&rest[..after]);
            out.push_str("***@");
            rest = &tail[credential + 1..];
        } else {
            out.push_str(&rest[..after]);
            rest = tail;
        }
    }
    out.push_str(rest);
    out
}
// 서버에 닿지 못함, 닿았으나 시간 안에 무응답, 응답 도중 실패를 구분
pub(super) const CONNECT_FAILED: &str = "could not establish a connection to the host";
pub(super) const RESOLVE_FAILED: &str = "Failed to resolve host";
pub(super) const NO_ANSWER: &str = "the host did not answer in time";
pub(super) fn classify_detail(url: &str, detail: &str, unreachable_hint: bool) -> String {
    let detail = sanitize_detail(detail);
    let url = sanitize_detail(url);

    // 주소 속 단어는 판정에서 제외
    let lowered = detail.to_ascii_lowercase();
    let words: Vec<&str> = lowered
        .split_whitespace()
        .filter(|word| !word.contains("://"))
        .collect();
    let words = words.join(" ");
    let says = |markers: &[&str]| markers.iter().any(|marker| words.contains(marker));

    // Windows 오류 문장은 표시 언어를 따르므로 번호로도 판정
    let dropped = says(&["reset", "forcibly closed", "connection closed", "aborted"])
        || says(&["(os error 10053)", "(os error 10054)"]);
    let unconnected = says(&["connect", "dns", "resolve", "host not found", "io error"])
        || says(&["(os error 10051)", "(os error 10060)", "(os error 10061)"])
        || says(&["(os error 10065)", "(os error 11001)", "(os error 11002)"]);
    let timed_out = says(&["timeout", "timed out"]);
    let note = if dropped || detail.starts_with(HOST_DROPPED) {
        String::new()
    } else if unconnected || (unreachable_hint && !timed_out) {
        format!(
            " ({CONNECT_FAILED} — it is likely blocked by a network firewall, offline, or not resolvable from this machine)"
        )
    } else if timed_out {
        format!(" ({NO_ANSWER} — the server is slow, or a firewall drops its replies)")
    } else {
        String::new()
    };
    format!("HTTP request to {url} failed: {detail}{note}")
}
static AGENT_CACHE: OnceLock<Mutex<AgentCache>> = OnceLock::new();
const MAX_CACHED_AGENTS: usize = 32;
#[derive(Default)]
struct AgentCache {
    agents: HashMap<String, ureq::Agent>,
    order: VecDeque<String>,
}
// 첫 주소가 연결 순서를 정하므로 자리를 지키고, 나머지는 DNS 순서와 무관하게 정렬
pub(super) fn agent_cache_key(parts: &UrlParts, addrs: &[SocketAddr]) -> String {
    let mut ips: Vec<String> = addrs.iter().map(|addr| addr.ip().to_string()).collect();
    if let Some((_, others)) = ips.split_first_mut() {
        others.sort();
    }
    format!(
        "{}|{}:{}|{}",
        parts.scheme,
        parts.host,
        parts.port,
        ips.join(",")
    )
}
// SSRF 검사가 확인한 주소만 돌려주는 고정 resolver: 검증 시점과 연결 시점의 대상이 항상
// 일치한다. SNI·인증서 검증은 URI 호스트명으로 그대로 진행된다.
#[derive(Debug)]
struct PinnedResolver {
    addrs: Vec<SocketAddr>,
}
impl Resolver for PinnedResolver {
    fn resolve(
        &self,
        _uri: &ureq::http::Uri,
        _config: &ureq::config::Config,
        _timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let mut out = self.empty();
        for addr in self.addrs.iter().take(16) {
            out.push(*addr);
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}
// 프로세스 공용 schannel 자격 증명
#[cfg(windows)]
static SCHANNEL_CRED: OnceLock<schannel::schannel_cred::SchannelCred> = OnceLock::new();
// https 전송을 schannel TLS로 감쌈 (OS 인증서 저장소·호스트명 검증)
#[cfg(windows)]
#[derive(Debug)]
struct SchannelConnector;
#[cfg(windows)]
impl<In: Transport> Connector<In> for SchannelConnector {
    type Out = Either<In, SchannelTransport>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        let Some(transport) = chained else {
            return Ok(None);
        };
        if !details.needs_tls() || transport.is_tls() {
            return Ok(Some(Either::A(transport)));
        }
        let host = details
            .uri
            .host()
            .unwrap_or_default()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let cred = match SCHANNEL_CRED.get() {
            Some(cred) => cred.clone(),
            None => {
                let acquired = schannel::schannel_cred::SchannelCred::builder()
                    .acquire(schannel::schannel_cred::Direction::Outbound)?;
                SCHANNEL_CRED.get_or_init(|| acquired).clone()
            }
        };
        let mut adapter = TransportAdapter::new(transport.boxed(), details.current_time.clone());
        adapter.set_timeout(details.timeout);
        let stream = schannel::tls_stream::Builder::new()
            .domain(&host)
            .connect(cred, adapter)
            .map_err(|error| match error {
                schannel::tls_stream::HandshakeError::Failure(error) => {
                    ureq::Error::Io(io::Error::new(
                        error.kind(),
                        format!("TLS handshake with {host} failed: {error}"),
                    ))
                }
                schannel::tls_stream::HandshakeError::Interrupted(_) => ureq::Error::Io(
                    io::Error::other(format!("TLS handshake with {host} was interrupted")),
                ),
            })?;
        let buffers = LazyBuffers::new(
            details.config.input_buffer_size(),
            details.config.output_buffer_size(),
        );
        Ok(Some(Either::B(SchannelTransport { buffers, stream })))
    }
}
#[cfg(windows)]
struct SchannelTransport {
    buffers: LazyBuffers,
    stream: schannel::tls_stream::TlsStream<TransportAdapter>,
}
#[cfg(windows)]
impl std::fmt::Debug for SchannelTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SchannelTransport").finish()
    }
}
#[cfg(windows)]
impl Transport for SchannelTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }
    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        io::Write::write_all(&mut self.stream, &self.buffers.output()[..amount])?;
        Ok(())
    }
    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        self.stream.get_mut().set_timeout(timeout);
        let amount = io::Read::read(&mut self.stream, self.buffers.input_append_buf())?;
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }
    fn is_open(&mut self) -> bool {
        self.stream.get_mut().get_mut().is_open()
    }
    fn is_tls(&self) -> bool {
        true
    }
}
fn cached_agent(key: &str, pinned: &[SocketAddr]) -> ureq::Agent {
    let cache = AGENT_CACHE.get_or_init(|| Mutex::new(AgentCache::default()));
    let mut cache = cache.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(agent) = cache.agents.get(key) {
        return agent.clone();
    }
    let config = ureq::Agent::config_builder()
        .max_redirects(0)
        // 환경 프록시 무시 (고정 resolver 가 프록시 주소를 대상 주소로 바꿈)
        .proxy(None)
        .http_status_as_error(false)
        .build();
    // Windows: OS TLS(schannel) 연결 체인 (ring·rustls 미사용)
    #[cfg(windows)]
    let connector =
        ().chain(ConnectProxyConnector::default())
            .chain(TcpConnector::default())
            .chain(SchannelConnector);
    #[cfg(not(windows))]
    let connector = DefaultConnector::default();
    // allow_private(검증 생략) 경로는 pinned가 비어 기본 resolver를 유지한다.
    let agent: ureq::Agent = if pinned.is_empty() {
        ureq::Agent::with_parts(config, connector, DefaultResolver::default())
    } else {
        ureq::Agent::with_parts(
            config,
            connector,
            PinnedResolver {
                addrs: pinned.to_vec(),
            },
        )
    };
    // FIFO 상한: 오래된 호스트 키부터 밀어내 무한 증식을 막는다(go maxTransports=32 동일).
    if cache.order.len() >= MAX_CACHED_AGENTS
        && let Some(evicted) = cache.order.pop_front()
    {
        cache.agents.remove(&evicted);
    }
    cache.agents.insert(key.to_string(), agent.clone());
    cache.order.push_back(key.to_string());
    agent
}
// 4. SSRF boundary ------------------------------------------------------------
pub fn ensure_url_allowed(url: &str, allow_private: bool) -> Result<(), String> {
    resolve_and_check(url, allow_private).map(|_| ())
}
// SSRF 검사와 함께 검증된 주소 집합을 돌려줘 Agent 캐시 키와 고정 resolver 재료로 쓴다.
pub(super) fn resolve_and_check(
    url: &str,
    allow_private: bool,
) -> Result<(UrlParts, Vec<SocketAddr>), String> {
    let parts = parse_url(url)?;
    if allow_private {
        return Ok((parts, Vec::new()));
    }
    let addrs = (parts.host.as_str(), parts.port)
        .to_socket_addrs()
        .map_err(|error| format!("{RESOLVE_FAILED} {}: {error}", parts.host))?;
    let mut sockets = Vec::new();
    for addr in addrs {
        if !is_allowed_ip(&addr.ip()) {
            return Err(format!(
                "Blocked non-public address {} for host {}",
                addr.ip(),
                parts.host
            ));
        }
        sockets.push(addr);
    }
    if sockets.is_empty() {
        return Err(format!(
            "Host {} did not resolve to any address",
            parts.host
        ));
    }
    Ok((parts, sockets))
}
// 로컬 개발 서버 접근을 위해 loopback(localhost/127.0.0.0/8/::1)은 허용한다.
// 그 외 사설·링크로컬·메타데이터 등 non-public 주소는 계속 차단한다.
fn is_allowed_ip(ip: &IpAddr) -> bool {
    is_public_ip(ip) || ip.is_loopback()
}
// 공개 페이지의 redirect 가 로컬 서비스에 닿지 않게, loopback hop 은 요청 URL 자체가
// loopback 일 때만 허용한다.
#[derive(Default)]
pub(super) struct LoopbackScope {
    requested: Option<bool>,
}
impl LoopbackScope {
    pub(super) fn admit(&mut self, host: &str, addrs: &[SocketAddr]) -> Result<(), String> {
        let Some(requested) = self.requested else {
            self.requested = Some(addrs.iter().all(|addr| addr.ip().is_loopback()));
            return Ok(());
        };
        let loopback = addrs.iter().find(|addr| addr.ip().is_loopback());
        if !requested && let Some(addr) = loopback {
            return Err(format!(
                "Blocked non-public address {} for host {host}: a public page may not redirect to loopback",
                addr.ip()
            ));
        }
        Ok(())
    }
}
pub(super) fn is_public_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            let is_shared = octets[0] == 100 && (octets[1] & 0xc0) == 0x40; // 100.64.0.0/10 CGNAT
            let is_this_network = octets[0] == 0; // 0.0.0.0/8
            let is_multicast_or_reserved = octets[0] >= 224; // 224.0.0.0/4 + 240.0.0.0/4
            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_documentation()
                || v4.is_unspecified()
                || is_shared
                || is_this_network
                || is_multicast_or_reserved)
        }
        IpAddr::V6(v6) => {
            if v6.is_loopback() || v6.is_unspecified() || v6.is_multicast() {
                return false;
            }
            // Canonicalize every IPv4-in-IPv6 embedding (mapped, compatible, NAT64, 6to4) and
            // re-check the embedded IPv4 so ::127.0.0.1 / 64:ff9b::7f00:1 / 2002:7f00:1:: cannot
            // smuggle a loopback/private target past the guard.
            if let Some(embedded) = embedded_ipv4(v6) {
                return is_public_ip(&IpAddr::V4(embedded));
            }
            let segments = v6.segments();
            let is_unique_local = (segments[0] & 0xfe00) == 0xfc00; // fc00::/7
            let is_link_local = (segments[0] & 0xffc0) == 0xfe80; // fe80::/10
            !(is_unique_local || is_link_local)
        }
    }
}
fn embedded_ipv4(v6: &Ipv6Addr) -> Option<Ipv4Addr> {
    let seg = v6.segments();
    // IPv4-mapped ::ffff:a.b.c.d and deprecated IPv4-compatible ::a.b.c.d (high 96 bits zero),
    // plus NAT64 well-known prefix 64:ff9b::/96 — all carry the IPv4 in the low 32 bits.
    let low_prefix = seg[0..5].iter().all(|&word| word == 0) && (seg[5] == 0 || seg[5] == 0xffff);
    let nat64 = seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6].iter().all(|&word| word == 0);
    if low_prefix || nat64 {
        return Some(Ipv4Addr::new(
            (seg[6] >> 8) as u8,
            (seg[6] & 0xff) as u8,
            (seg[7] >> 8) as u8,
            (seg[7] & 0xff) as u8,
        ));
    }
    // 6to4 2002::/16 carries the IPv4 in the second and third 16-bit groups.
    if seg[0] == 0x2002 {
        return Some(Ipv4Addr::new(
            (seg[1] >> 8) as u8,
            (seg[1] & 0xff) as u8,
            (seg[2] >> 8) as u8,
            (seg[2] & 0xff) as u8,
        ));
    }
    None
}
// 5. URL parsing / resolution -------------------------------------------------
pub(super) struct UrlParts {
    pub(super) scheme: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) uri: Uri,
}
pub(super) fn parse_url(url: &str) -> Result<UrlParts, String> {
    let (scheme, _) = url
        .split_once("://")
        .ok_or_else(|| "URL must include an http:// or https:// scheme".to_string())?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err("Only http:// and https:// URL schemes are accepted".to_string());
    }
    let parsed = Uri::try_from(url).map_err(|error| format!("Invalid URL: {error}"))?;
    let authority = parsed
        .authority()
        .ok_or_else(|| "URL host is required".to_string())?;
    let (userinfo, host_port) = match authority.as_str().rsplit_once('@') {
        Some((userinfo, host_port)) => (userinfo, host_port),
        None => ("", authority.as_str()),
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, explicit_port) = if let Some(rest) = host_port.strip_prefix('[') {
        let (addr, tail) = rest
            .split_once(']')
            .ok_or_else(|| "Invalid IPv6 authority: missing ']'".to_string())?;
        let port = match tail.strip_prefix(':') {
            Some(text) if !text.is_empty() => Some(
                text.parse::<u16>()
                    .map_err(|error| format!("Invalid port: {error}"))?,
            ),
            Some(_) => None,
            None if tail.is_empty() => None,
            None => return Err(format!("Invalid URL authority: {host_port}")),
        };
        (addr.to_ascii_lowercase(), port)
    } else {
        match host_port.rsplit_once(':') {
            Some((host, port_text)) if !port_text.is_empty() => (
                host.to_ascii_lowercase(),
                Some(
                    port_text
                        .parse::<u16>()
                        .map_err(|error| format!("Invalid port: {error}"))?,
                ),
            ),
            Some((host, _)) => (host.to_ascii_lowercase(), None),
            None => (host_port.to_ascii_lowercase(), None),
        }
    };
    if host.is_empty() {
        return Err("URL host is required".to_string());
    }
    let port = explicit_port.unwrap_or(default_port);
    let host_text = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.clone()
    };
    let mut normalized = format!("{scheme}://");
    if !userinfo.is_empty() {
        normalized.push_str(userinfo);
        normalized.push('@');
    }
    normalized.push_str(&host_text);
    if let Some(port) = explicit_port {
        normalized.push_str(&format!(":{port}"));
    }
    normalized.push_str(parsed.path_and_query().map_or("/", |item| item.as_str()));
    let uri =
        Uri::try_from(normalized.as_str()).map_err(|error| format!("Invalid URL: {error}"))?;
    Ok(UrlParts {
        scheme,
        host,
        port,
        uri,
    })
}
// Resolve a possibly-relative target (redirect Location or <a href>) against a base URL.
pub fn resolve_url(base: &str, target: &str) -> String {
    let target = target.trim();

    // 자체 scheme 보유 참조
    let scheme_len = target
        .bytes()
        .position(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.')))
        .unwrap_or(target.len());
    let has_scheme = target.as_bytes().get(scheme_len) == Some(&b':')
        && target.as_bytes()[0].is_ascii_alphabetic();
    if has_scheme {
        return target.to_string();
    }
    let Ok(parts) = parse_url(base) else {
        return target.to_string();
    };

    // 네트워크 경로 참조
    if let Some(rest) = target.strip_prefix("//") {
        return format!("{}://{}", parts.scheme, rest);
    }

    // base 권한·경로·쿼리
    let default_port = if parts.scheme == "https" { 443 } else { 80 };
    let host = if parts.host.contains(':') {
        format!("[{}]", parts.host)
    } else {
        parts.host.clone()
    };
    let authority = if parts.port == default_port {
        host
    } else {
        format!("{host}:{}", parts.port)
    };
    let after_scheme = base.split_once("://").map_or("", |(_, rest)| rest);
    let base_tail = after_scheme
        .find(['/', '?', '#'])
        .map_or("", |index| &after_scheme[index..]);
    let base_tail = base_tail.split('#').next().unwrap_or(base_tail);
    let (base_path, base_query) = match base_tail.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (base_tail, None),
    };
    let base_path = if base_path.is_empty() { "/" } else { base_path };

    // 참조 경로·쿼리·프래그먼트
    let (reference, fragment) = match target.split_once('#') {
        Some((reference, fragment)) => (reference, Some(fragment)),
        None => (target, None),
    };
    let (ref_path, ref_query) = match reference.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (reference, None),
    };

    // 경로 병합·점 세그먼트 제거 (RFC 3986 5.2)
    let (path, query) = if ref_path.is_empty() {
        (base_path.to_string(), ref_query.or(base_query))
    } else {
        let merged = if ref_path.starts_with('/') {
            ref_path.to_string()
        } else {
            let dir_end = base_path.rfind('/').map_or(0, |index| index + 1);
            format!("{}{ref_path}", &base_path[..dir_end])
        };
        let mut segments: Vec<&str> = Vec::new();
        let mut pending = merged.split('/').skip(1).peekable();
        while let Some(segment) = pending.next() {
            let dot = matches!(segment, "." | "..");
            if segment == ".." {
                segments.pop();
            }
            if !dot {
                segments.push(segment);
            } else if pending.peek().is_none() {
                segments.push("");
            }
        }
        (format!("/{}", segments.join("/")), ref_query)
    };
    let mut resolved = format!("{}://{authority}{path}", parts.scheme);
    if let Some(query) = query {
        resolved.push('?');
        resolved.push_str(query);
    }
    if let Some(fragment) = fragment {
        resolved.push('#');
        resolved.push_str(fragment);
    }
    resolved
}
// 6. Body decoding / limit errors ---------------------------------------------
// BOM → Content-Type 헤더 → 문서 안 선언(HTML·XML 만) → UTF-8·EUC-KR·UTF-16 판별 순서.
pub fn decode_body(content_type: &str, body: &[u8]) -> String {
    if let Some((encoding, _)) = Encoding::for_bom(body) {
        return encoding.decode(body).0.into_owned();
    }
    let lowered = content_type.trim().to_ascii_lowercase();
    let markup = lowered.contains("html")
        || lowered.contains("xml")
        || (lowered.is_empty() && body.trim_ascii_start().starts_with(b"<"));
    let mut encoding = label_after(&lowered, "charset").and_then(|label| charset_encoding(&label));
    if encoding.is_none() && markup {
        // ASCII 로 읽힌 선언이 UTF-16 을 말하면 거짓이므로 제외
        encoding = document_charset(body)
            .and_then(|label| charset_encoding(&label))
            .filter(|encoding| encoding.is_ascii_compatible());
    }
    match encoding {
        Some(encoding) if encoding != UTF_8 && !is_utf8_as_latin(encoding, body) => {
            encoding.decode(body).0.into_owned()
        }
        _ => decode_bytes(body.to_vec()).text,
    }
}
// Latin-1 계열로 잘못 선언된 UTF-8 본문
fn is_utf8_as_latin(declared: &'static Encoding, body: &[u8]) -> bool {
    (declared == WINDOWS_1252 || declared == ISO_8859_15)
        && !body.is_ascii()
        && std::str::from_utf8(body).is_ok()
}
fn charset_encoding(label: &str) -> Option<&'static Encoding> {
    // WHATWG 표에 없는 CP949 별칭
    let label = match label {
        "cp949" | "ms949" | "uhc" | "x-windows-949" => "euc-kr",
        other => other,
    };
    Encoding::for_label_no_replacement(label.as_bytes())
}
fn document_charset(body: &[u8]) -> Option<String> {
    let head =
        String::from_utf8_lossy(&body[..body.len().min(CHARSET_SCAN_BYTES)]).to_ascii_lowercase();
    let declaration = head
        .trim_start()
        .strip_prefix("<?xml")
        .and_then(|rest| rest.split_once("?>"));
    if let Some((attributes, _)) = declaration
        && let Some(label) = label_after(attributes, "encoding")
    {
        return Some(label);
    }
    meta_tags(&head)
        .into_iter()
        .filter(|tag| !tag.contains("name=") && !tag.contains("property="))
        .find_map(|tag| label_after(tag, "charset"))
}
// 소문자 텍스트에서 `key = "value"` 의 값
fn label_after(lowered: &str, key: &str) -> Option<String> {
    let (_, tail) = lowered.split_once(key)?;
    let tail = tail
        .trim_start()
        .strip_prefix('=')?
        .trim_start_matches(['"', '\'', ' ']);
    let end = tail
        .find([';', '"', '\'', ' ', '>', '/'])
        .unwrap_or(tail.len());
    let value = tail[..end].trim();
    (!value.is_empty()).then(|| value.to_string())
}
// 주석·script·style 내부를 건너뛴 <meta> 태그 목록
fn meta_tags(html: &str) -> Vec<&str> {
    let lowered = html.to_ascii_lowercase();
    let mut tags = Vec::new();
    let mut position = 0;
    while let Some(open) = lowered[position..].find('<') {
        let start = position + open;
        let rest = &lowered[start..];
        let close = if rest.starts_with("<!--") {
            "-->"
        } else if rest.starts_with("<script") {
            "</script"
        } else if rest.starts_with("<style") {
            "</style"
        } else {
            ">"
        };
        let length = rest
            .find(close)
            .map_or(rest.len(), |index| index + close.len());
        if rest.starts_with("<meta") {
            tags.push(&html[start..start + length]);
        }
        position = start + length;
    }
    tags
}
// 텍스트로 돌려주면 깨지는 본문의 이름
pub fn binary_body(content_type: &str, body: &[u8]) -> Option<&'static str> {
    if body.starts_with(b"%PDF-") {
        return Some("a PDF document");
    }
    let lowered = content_type.to_ascii_lowercase();
    let declared_text = lowered.contains("html") || lowered.contains("utf-16");
    (!declared_text && body.contains(&0) && !looks_utf16(body)).then_some("binary data")
}
// limit 초과는 maxBytes 증액이 해법임을 에러 문장에 직접 싣는다(에이전트 재시도 유도).
pub(super) fn body_limit_error(max_bytes: u64, detail: &str) -> String {
    let lowered = detail.to_ascii_lowercase();
    let exceeded = lowered.contains("exceed") || lowered.contains("larger than");
    if exceeded && max_bytes >= MAX_ALLOWED_BYTES {
        format!(
            "Response body exceeds the hard {MAX_ALLOWED_BYTES}-byte ceiling, which no option raises; fetch it with another tool such as curl"
        )
    } else if exceeded {
        format!("Response body exceeds the {max_bytes}-byte limit; retry with a larger maxBytes")
    } else {
        format!("Failed to read response body (limit {max_bytes} bytes): {detail}")
    }
}
// 7. Dump modes ---------------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DumpMode {
    Html,
    Text,
    Markdown,
    Links,
    Readability,
}
pub fn parse_dump(value: &str) -> Result<DumpMode, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "html" => Ok(DumpMode::Html),
        "text" | "txt" => Ok(DumpMode::Text),
        "markdown" | "md" => Ok(DumpMode::Markdown),
        "links" => Ok(DumpMode::Links),
        "readability" | "article" | "readable" => Ok(DumpMode::Readability),
        other => Err(format!(
            "Unknown dump mode '{other}' (use html|text|markdown|links|readability)"
        )),
    }
}
// Render an HTML document into the requested dump form. base resolves relative links.
pub fn render_html(mode: DumpMode, html: &str, base: Option<&str>) -> Result<String, String> {
    match mode {
        DumpMode::Html => Ok(html.to_string()),
        DumpMode::Text => Ok(html_to_text(html)),
        DumpMode::Markdown => Ok(html_to_markdown_at(html, base)),
        DumpMode::Links => Ok(html_links(html, base).join("\n")),
        DumpMode::Readability => {
            let doc = html_readability(html);
            Ok(if doc.title.is_empty() {
                doc.text
            } else {
                format!("# {}\n\n{}", doc.title, doc.text)
            })
        }
    }
}
// 읽을 내용이 없는 렌더 결과의 사유 (내용이 있으면 None)
pub fn empty_render_reason(
    mode: DumpMode,
    html: &str,
    rendered: &str,
    base: Option<&str>,
) -> Option<String> {
    if html.trim().is_empty() {
        return Some("the body is empty".to_string());
    }
    // readability 제목 줄만 있는 결과는 본문 없음으로 판정
    let visible = match mode {
        DumpMode::Html => return None,
        DumpMode::Readability if rendered.starts_with("# ") => {
            rendered.split_once("\n\n").map_or("", |(_, text)| text)
        }
        _ => rendered,
    };
    if !visible.trim().is_empty() || !html_to_text(html).trim().is_empty() {
        return None;
    }
    Some(match meta_refresh_target(html, base) {
        Some(target) => {
            format!("the page only redirects to {target} through a meta refresh; use that URL")
        }
        None => {
            "the page has no readable text without running its scripts; dump html shows the source"
                .to_string()
        }
    })
}
fn meta_refresh_target(html: &str, base: Option<&str>) -> Option<String> {
    let (tag, start) = meta_tags(html).into_iter().find_map(|tag| {
        let lowered = tag.to_ascii_lowercase();
        let refresh = lowered.contains("http-equiv") && lowered.contains("refresh");
        let start = lowered.find("url=")? + 4;
        refresh.then_some((tag, start))
    })?;
    let value = tag[start..].trim_start_matches([' ', '"', '\'']);
    let end = value.find(['"', '\'', '>']).unwrap_or(value.len());
    let target = value[..end].trim().replace("&amp;", "&");
    Some(match base {
        Some(base) => resolve_url(base, &target),
        None => target,
    })
}
// 8. Test fixtures ------------------------------------------------------------
// 기억된 주소는 닫혔고 다른 주소가 답하는 호스트, 주소는 연결할 순서
#[cfg(test)]
pub(super) fn host_with_stale_address(
    host: &str,
) -> (String, UrlParts, Vec<SocketAddr>, thread::JoinHandle<usize>) {
    let (live_url, server) = serve_loopback_http(0, |_| {
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nlive".to_string()
    });
    let port = parse_url(&live_url).unwrap().port;
    let url = format!("http://{host}:{port}/");
    let parts = parse_url(&url).unwrap();
    // 셋째는 답이 오지 않는 문서용 주소 (RFC 5737)
    let [live, closed, silent] =
        [[127, 0, 0, 1], [127, 0, 0, 2], [192, 0, 2, 1]].map(|ip| SocketAddr::from((ip, port)));
    DIALER.note_open(&parts.host, port, closed);
    let addrs = vec![live, closed, silent];
    let chosen = DIALER.choose_address(&url, &parts, addrs, DialTerms::default());
    let chosen = chosen.unwrap();
    assert_eq!(chosen[0], closed);
    (url, parts, chosen, server)
}
// 응답 후 연결 유지 (127.0.0.1 리셋 회피)
#[cfg(test)]
pub(crate) fn serve_loopback_http<F>(
    resets: usize,
    respond: F,
) -> (String, std::thread::JoinHandle<usize>)
where
    F: FnOnce(&str) -> String + Send + 'static,
{
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let server = std::thread::spawn(move || {
        // 연결 대기 상한 (실패 테스트 hang 방지)
        let accept_within_deadline = || {
            let started = Instant::now();
            while started.elapsed() < Duration::from_secs(5) {
                if let Ok((stream, _)) = listener.accept() {
                    stream.set_nonblocking(false).unwrap();
                    return Some(stream);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            None
        };
        // 요청 미수신 종료 (RST 유발)
        for accepted in 0..resets {
            let Some(stream) = accept_within_deadline() else {
                return accepted;
            };
            let mut probe = [0u8; 1];
            let _ = stream.peek(&mut probe);
        }
        let Some(mut stream) = accept_within_deadline() else {
            return resets;
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0u8; 4096];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let response = respond(&String::from_utf8_lossy(&request));
        let _ = stream.write_all(response.as_bytes());
        // 종료 미전달 연결 대기 상한
        let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
        while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
        resets + 1
    });
    (url, server)
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn closed_remembered_address_gives_way_to_another() {
        let (url, parts, addrs, server) = host_with_stale_address("stale-ureq.test");
        let agent = cached_agent(&agent_cache_key(&parts, &addrs), &addrs);
        let request = agent.get(&url).config();
        let request = request.timeout_global(Some(Duration::from_secs(10)));
        let response = request.build().call().unwrap();
        assert_eq!(response.status().as_u16(), 200);
        server.join().unwrap();
    }
    #[test]
    fn agent_key_keeps_the_lead_and_sorts_the_rest() {
        let parts = parse_url("http://example.test/").unwrap();
        let key_of = |hosts: [u8; 3]| {
            let addrs = hosts.map(|host| SocketAddr::from(([192, 0, 2, host], 80)));
            agent_cache_key(&parts, &addrs)
        };
        assert_eq!(key_of([1, 2, 3]), key_of([1, 3, 2]));
        assert_ne!(key_of([1, 2, 3]), key_of([2, 1, 3]));
    }
    #[test]
    fn blocks_private_hosts() {
        for url in [
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            assert!(
                ensure_url_allowed(url, false).is_err(),
                "{url} should be blocked"
            );
        }
    }
    #[test]
    fn allows_loopback_hosts() {
        // localhost(loopback) 대상은 로컬 개발 서버 접근을 위해 SSRF guard를 통과한다.
        for url in [
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/",
            "http://[::1]/",
            "http://localhost/",
        ] {
            assert!(
                ensure_url_allowed(url, false).is_ok(),
                "{url} should be allowed"
            );
        }
    }
    #[test]
    fn allow_private_flag_bypasses_guard() {
        assert!(ensure_url_allowed("http://127.0.0.1/", true).is_ok());
    }
    #[test]
    fn rejects_parser_differential_urls() {
        for url in [
            "http://192.168.1.1:8080\\@example.com/",
            "http://LOCALHOST:8080\\@example.com/",
            "http://LOCALHOST:8080/a b",
            "http://127.0.0.1:8080/a b",
            "http://example.com/a<b",
            "http://example.com%20/",
            "http://bücher.example/",
        ] {
            let error = ensure_url_allowed(url, false).unwrap_err();
            assert!(error.contains("Invalid URL"), "{url}: {error}");
        }
    }
    #[test]
    fn rejects_differential_url_without_connecting() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}\\@example.com/");
        let error = http_fetch(&url, &FetchOptions::default(), false).unwrap_err();
        assert!(error.contains("Invalid URL"), "{url}: {error}");
        assert!(
            matches!(
                listener.accept(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock
            ),
            "invalid URL reached the loopback listener"
        );
    }
    #[test]
    fn parse_url_normalizes_host_case_and_rejects_bad_ports() {
        let parts = parse_url("http://LOCALHOST:8080/a?b=1").unwrap();
        assert_eq!(parts.scheme, "http");
        assert_eq!(parts.host, "localhost");
        assert_eq!(parts.port, 8080);
        assert_eq!(parts.uri.to_string(), "http://localhost:8080/a?b=1");
        let parts = parse_url("http://[::1]:8080/a").unwrap();
        assert_eq!(parts.host, "::1");
        assert_eq!(parts.port, 8080);
        assert_eq!(parts.uri.to_string(), "http://[::1]:8080/a");
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "Dummy:Dummy";
        let parts = parse_url(&format!("http://{login}@LOCALHOST.:8080/a?b=1")).unwrap();
        assert_eq!(parts.host, "localhost.");
        assert_eq!(
            parts.uri.to_string(),
            format!("http://{login}@localhost.:8080/a?b=1")
        );
        assert!(parse_url("http://example.com:notaport/").is_err());
        assert!(parse_url("http://[::1]:notaport/").is_err());
    }
    #[test]
    fn classifies_unreachable_unanswered_and_dropped() {
        let url = "http://ex.com/";
        for (detail, hint, expected) in [
            ("timeout: connect", false, CONNECT_FAILED),
            ("timeout: resolve", false, CONNECT_FAILED),
            ("host not found", false, CONNECT_FAILED),
            ("client error (Connect)", true, CONNECT_FAILED),
            ("error sending request", true, CONNECT_FAILED),
            ("timeout: receive response", false, NO_ANSWER),
            ("timeout: global", false, NO_ANSWER),
            (
                "error for uri (http://ex.com/?q=connect+dns): operation timed out",
                true,
                NO_ANSWER,
            ),
            ("io: Connection reset by peer (os error 104)", true, ""),
            ("io: connection was forcibly closed", false, ""),
            (
                "io: 연결을 거부했습니다. (os error 10061)",
                false,
                CONNECT_FAILED,
            ),
            (
                "io: 호스트를 알 수 없습니다. (os error 11001)",
                false,
                CONNECT_FAILED,
            ),
            ("io: 연결을 강제로 끊었습니다. (os error 10054)", true, ""),
            ("protocol: bad header", false, ""),
        ] {
            let text = classify_detail(url, detail, hint);
            for sentence in [CONNECT_FAILED, NO_ANSWER] {
                assert_eq!(text.contains(sentence), sentence == expected, "{text}");
            }
        }
    }
    #[test]
    fn silent_server_is_not_called_unreachable() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/?q=connect", listener.local_addr().unwrap());
        let opts = FetchOptions {
            timeout_ms: 1_000,
            ..FetchOptions::default()
        };
        let silent = http_fetch(&url, &opts, false).unwrap_err();
        assert!(
            silent.contains("Fetch exceeded") || silent.contains(NO_ANSWER),
            "{silent}"
        );

        drop(listener);
        let opts = FetchOptions::default();
        let closed = http_fetch(&url, &opts, false).unwrap_err();
        assert!(closed.contains(CONNECT_FAILED), "{closed}");
    }
    // 403 회피용 기본 헤더 ----------------------------------------------------
    #[test]
    fn default_headers_match_browser_gated_servers() {
        let (url, server) = serve_loopback_http(0, |request| {
            let request = request.to_ascii_lowercase();
            let allowed = request.contains("user-agent: mozilla/5.0")
                && request.contains("accept: text/html,application/xhtml+xml")
                && request.contains("accept-language: en-us,en;q=0.9")
                && request.contains("upgrade-insecure-requests: 1")
                && request.contains("sec-fetch-mode: navigate")
                && request.contains("sec-ch-ua-platform:");
            let (status, body) = if allowed {
                ("200 OK", "ok")
            } else {
                ("403 Forbidden", "blocked")
            };
            format!(
                "HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });

        let page = http_fetch(&url, &FetchOptions::default(), false).unwrap();

        server.join().unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body_text(), "ok");
    }
    // 두 빌드 모두 가진 ureq 경로의 요청 머리글
    fn ureq_request(user_agent: &str, form: Option<FormPost>) -> String {
        let (sender, inbox) = mpsc::channel();
        let (url, server) = serve_loopback_http(0, move |request| {
            sender.send(request.to_lowercase()).unwrap();
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_string()
        });
        let job = FetchJob {
            url,
            form,
            opts: FetchOptions {
                user_agent: user_agent.to_string(),
                ..FetchOptions::default()
            },
            allow_private: false,
        };
        assert_eq!(job.run_buffered().unwrap().status, 200);
        server.join().unwrap();
        inbox.recv().unwrap()
    }
    #[test]
    fn client_hints_go_only_with_the_chrome_identity() {
        let form = || {
            Some(FormPost {
                body: "q=1".to_string(),
                referer: "http://127.0.0.1/".to_string(),
            })
        };
        for request in [
            ureq_request(DEFAULT_USER_AGENT, None),
            ureq_request(DEFAULT_USER_AGENT, form()),
        ] {
            assert!(request.contains("sec-ch-ua: \"not/a)brand\""), "{request}");
            assert!(
                request.contains("sec-ch-ua-platform: \"windows\""),
                "{request}"
            );
        }
        for request in [
            ureq_request(crate::core::web::fallback::SECOND_USER_AGENT, None),
            ureq_request("Mozilla/5.0 Firefox/140.0", form()),
        ] {
            assert!(!request.contains("sec-ch-ua"), "{request}");
        }
    }
    #[test]
    fn errors_mask_credentials_and_secret_query_values() {
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "dummy:dummy";
        let with_login = format!("GET https://{login}@h/p?q=1&access_token=DUMMY&page=2 failed");
        for (text, expected) in [
            (
                with_login.as_str(),
                "GET https://***@h/p?q=1&access_token=***&page=2 failed",
            ),
            (
                "for uri (https://h/p?X-Amz-Signature=DUM?MY): timed out",
                "for uri (https://h/p?X-Amz-Signature=*** timed out",
            ),
            (
                "https://h/p?next=/a?token=DUMMY#x",
                "https://h/p?next=/a?token=***#x",
            ),
            (
                "https://h/#access_token=DUMMY",
                "https://h/#access_token=***",
            ),
            (
                "https://h/p?q=rust&page=2 & more?",
                "https://h/p?q=rust&page=2 & more?",
            ),
        ] {
            assert_eq!(sanitize_detail(text), expected);
        }
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/p?token=DUMMY", closed.local_addr().unwrap());
        drop(closed);
        let error = http_fetch(&url, &FetchOptions::default(), false).unwrap_err();
        assert!(
            error.contains("token=***") && !error.contains("DUMMY"),
            "{error}"
        );
    }
    #[test]
    fn rejects_non_http_schemes() {
        assert!(ensure_url_allowed("file:///etc/passwd", false).is_err());
        assert!(ensure_url_allowed("ftp://example.com/", false).is_err());
    }
    #[test]
    fn classifies_public_vs_private_ips() {
        assert!(is_public_ip(&IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
        assert!(is_public_ip(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        // Multicast (224/4) and reserved class-E (240/4) are non-public.
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(224, 0, 0, 1))));
        assert!(!is_public_ip(&IpAddr::V4(Ipv4Addr::new(240, 0, 0, 1))));
    }
    #[test]
    fn allowed_ip_permits_loopback_only_among_private() {
        // is_allowed_ip = public 또는 loopback. loopback만 예외이고 나머지 사설은 여전히 거부한다.
        assert!(is_allowed_ip(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_allowed_ip(&IpAddr::V4(Ipv4Addr::new(127, 9, 9, 9))));
        assert!(is_allowed_ip(&"::1".parse().unwrap()));
        assert!(is_allowed_ip(&IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_allowed_ip(&IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))));
        assert!(!is_allowed_ip(&IpAddr::V4(Ipv4Addr::new(
            169, 254, 169, 254
        ))));
        // IPv4-mapped loopback 같은 내장 형태는 예외로 인정하지 않아 계속 차단된다.
        assert!(!is_allowed_ip(&"::ffff:127.0.0.1".parse().unwrap()));
    }
    #[test]
    fn loopback_redirects_need_a_loopback_request() {
        let public: Vec<SocketAddr> = vec!["8.8.8.8:80".parse().unwrap()];
        let local: Vec<SocketAddr> = vec!["127.0.0.1:80".parse().unwrap()];
        let mixed = [public.clone(), local.clone()].concat();
        for requested in [&public, &mixed] {
            let mut scope = LoopbackScope::default();
            scope.admit("public.example", requested).unwrap();
            let error = scope.admit("localhost", &local).unwrap_err();
            assert!(error.contains("Blocked non-public address"), "{error}");
            scope.admit("public.example", &public).unwrap();
        }
        let mut scope = LoopbackScope::default();
        scope.admit("localhost", &local).unwrap();
        scope.admit("public.example", &public).unwrap();
        scope.admit("localhost", &local).unwrap();
    }
    #[test]
    fn blocks_ipv4_embedded_in_ipv6() {
        // IPv4-in-IPv6 forms that resolve to loopback/private/metadata must be rejected.
        for url in [
            "http://[::127.0.0.1]/",            // IPv4-compatible
            "http://[::ffff:127.0.0.1]/",       // IPv4-mapped
            "http://[::ffff:169.254.169.254]/", // mapped metadata
            "http://[64:ff9b::7f00:1]/",        // NAT64 -> 127.0.0.1
            "http://[2002:7f00:1::]/",          // 6to4 -> 127.0.0.1
            "http://[2002:a00:1::]/",           // 6to4 -> 10.0.0.1
        ] {
            assert!(
                ensure_url_allowed(url, false).is_err(),
                "{url} should be blocked"
            );
        }
        // A genuine global IPv6 stays allowed (subject to DNS-free literal check).
        assert!(is_public_ip(&"2606:4700:4700::1111".parse().unwrap()));
    }
    #[test]
    fn resolves_relative_and_root_urls() {
        assert_eq!(resolve_url("https://ex.com/a/b", "/c"), "https://ex.com/c");
        assert_eq!(resolve_url("https://ex.com/a/b", "c"), "https://ex.com/a/c");
        assert_eq!(
            resolve_url("https://ex.com/a/b", "https://other.com/x"),
            "https://other.com/x"
        );
        assert_eq!(
            resolve_url("https://ex.com/a", "//cdn.com/x"),
            "https://cdn.com/x"
        );
    }
    #[test]
    fn resolves_rfc3986_reference_examples() {
        // RFC 3986 5.4 예제
        let base = "http://a/b/c/d;p?q";
        for (reference, expected) in [
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q#s"),
            ("g#s", "http://a/b/c/g#s"),
            ("g?y#s", "http://a/b/c/g?y#s"),
            (";x", "http://a/b/c/;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y#s"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g#s/./x", "http://a/b/c/g#s/./x"),
        ] {
            assert_eq!(resolve_url(base, reference), expected, "{reference}");
        }
    }
    #[test]
    fn resolves_scheme_and_base_edge_cases() {
        // 상대 참조 해석
        for (base, reference, expected) in [
            ("https://h/a/list", "?page=2", "https://h/a/list?page=2"),
            ("https://h/a/list?q=1#top", "#x", "https://h/a/list?q=1#x"),
            ("https://h", "?page=2", "https://h/?page=2"),
            ("https://h?old=1", "p", "https://h/p"),
            ("https://h/a/list", "./a:b", "https://h/a/a:b"),
            ("https://h/a/list", "1x:y", "https://h/a/1x:y"),
            (
                "http://127.0.0.1:8080/a/b",
                "../c?d#e",
                "http://127.0.0.1:8080/c?d#e",
            ),
            ("http://[::1]:8080/a", "/b", "http://[::1]:8080/b"),
            ("https://ex.com:443/a", "b", "https://ex.com/b"),
        ] {
            assert_eq!(resolve_url(base, reference), expected, "{reference}");
        }
        // 자체 scheme 참조 원문 유지
        for target in [
            "HTTPS://X/",
            "Http://x/y",
            "data:text/plain,hi",
            "ftp://f/x",
            "mailto:x@example.com",
            "javascript:void(0)",
            "tel:+1",
        ] {
            assert_eq!(resolve_url("https://h/a/list", target), target);
        }
    }
    #[test]
    fn redirect_hops_stay_guarded() {
        for (location, expected) in [
            (
                "HTTP://169.254.169.254/latest/",
                "Blocked non-public address",
            ),
            ("//10.0.0.1/admin", "Blocked non-public address"),
            ("ftp://example.com/file", "Only http:// and https://"),
            (
                "javascript:alert(1)",
                "must include an http:// or https:// scheme",
            ),
            ("http://192.168.1.1:8080\\@example.com/", "Invalid URL"),
            ("http://LOCALHOST:8080/a b", "Invalid URL"),
        ] {
            let (url, server) = serve_loopback_http(0, move |_| {
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            });
            let error = http_fetch(&url, &FetchOptions::default(), false).unwrap_err();
            server.join().unwrap();
            assert!(error.contains(expected), "{location}: {error}");
        }
    }
    #[test]
    fn renders_deep_nesting_in_every_mode() {
        let html = format!(
            "<p><a href=\"/x\">deep</a></p>{}tail",
            "<div>".repeat(100_000)
        );
        for (mode, expected) in [
            (DumpMode::Html, html.as_str()),
            (DumpMode::Text, "deep\n\ntail"),
            (DumpMode::Markdown, "[deep](https://ex.com/x)\n\ntail"),
            (DumpMode::Links, "https://ex.com/x"),
            (DumpMode::Readability, "deep\n\ntail"),
        ] {
            let rendered = render_html(mode, &html, Some("https://ex.com/")).unwrap();
            assert_eq!(rendered, expected, "{mode:?}");
        }
    }
    #[test]
    fn renders_dump_modes() {
        let html = "<html><head><title>T</title></head><body><h1>Title</h1><p>Body <a href=\"/x\">x</a></p></body></html>";
        assert_eq!(
            render_html(DumpMode::Text, html, None).unwrap(),
            "Title\n\nBody x"
        );
        assert_eq!(
            render_html(DumpMode::Links, html, Some("https://ex.com/")).unwrap(),
            "https://ex.com/x"
        );
        assert!(
            render_html(DumpMode::Readability, html, None)
                .unwrap()
                .starts_with("# T")
        );
    }
    #[test]
    fn parses_dump_modes() {
        assert_eq!(parse_dump("MD").unwrap(), DumpMode::Markdown);
        assert_eq!(parse_dump("links").unwrap(), DumpMode::Links);
        assert!(parse_dump("bogus").is_err());
    }
    #[test]
    fn decodes_euc_kr_body_via_content_type() {
        // EUC-KR "한글"(C7D1 B1DB)이 lossy UTF-8 경로로 깨지지 않아야 한다.
        let page = FetchedPage {
            status: 200,
            content_type: "text/html; charset=euc-kr".to_string(),
            body: vec![0xC7, 0xD1, 0xB1, 0xDB],
            final_url: "http://example.com/".to_string(),
            challenge: None,
        };
        assert_eq!(page.body_text(), "한글");
    }
    #[test]
    fn decodes_charset_from_meta_tag() {
        // 헤더에 charset이 없으면 문서 앞부분의 meta 선언으로 폴백한다.
        let mut body = b"<html><head><meta charset=\"euc-kr\"></head><body>".to_vec();
        body.extend([0xC7, 0xD1, 0xB1, 0xDB]);
        body.extend_from_slice(b"</body></html>");
        let page = FetchedPage {
            status: 200,
            content_type: "text/html".to_string(),
            body,
            final_url: String::new(),
            challenge: None,
        };
        assert!(page.body_text().contains("한글"), "{}", page.body_text());
    }
    #[test]
    fn utf8_body_declared_as_latin_is_read_as_utf8() {
        let utf8 = "<p>café 한글</p>";
        for content_type in [
            "text/html; charset=iso-8859-1",
            "text/html; charset=windows-1252",
            "text/plain; charset=\"ISO-8859-15\"",
        ] {
            assert_eq!(decode_body(content_type, utf8.as_bytes()), utf8);
        }
        let declared = format!("<meta charset=latin1>{utf8}");
        assert_eq!(decode_body("text/html", declared.as_bytes()), declared);
    }
    #[test]
    fn true_legacy_bodies_keep_their_declared_charset() {
        for (charset, body, expected) in [
            (
                "iso-8859-1",
                &b"caf\xE9 \xC3 la carte"[..],
                "café Ã la carte",
            ),
            // UTF-8 로 읽히는 글자와 읽히지 않는 글자가 섞인 본문
            ("windows-1252", b"\xC3\xA9 caf\xE9 \x80", "Ã© café €"),
            ("euc-kr", b"\xC7\xD1\xB1\xDB", "한글"),
            // UTF-8 로도 읽히는 EUC-KR 바이트
            ("euc-kr", b"\xC2\xA1", "징"),
        ] {
            let content_type = format!("text/html; charset={charset}");
            assert_eq!(decode_body(&content_type, body), expected);
        }
    }
    #[test]
    fn body_limit_error_hints_max_bytes() {
        // limit 초과 응답은 maxBytes 증액 힌트를 담은 에러로 끝나야 한다.
        let (url, server) = serve_loopback_http(0, |_| {
            let body = "x".repeat(4096);
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let opts = FetchOptions {
            max_bytes: 1024,
            ..FetchOptions::default()
        };
        let error = http_fetch(&url, &opts, false).unwrap_err();
        server.join().unwrap();
        assert!(error.contains("maxBytes"), "{error}");
    }
    // 응답 전 연결 리셋 재시도 ------------------------------------------------
    #[test]
    fn retries_get_after_reset_before_response() {
        // 리셋 1회 + 성공 1회
        let (url, server) = serve_loopback_http(1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let page = http_fetch(&url, &FetchOptions::default(), false).unwrap();
        assert_eq!(page.body_text(), "hello");
        assert_eq!(server.join().unwrap(), 2);
    }
    #[test]
    fn retried_download_writes_body_once() {
        let (url, server) = serve_loopback_http(1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let mut written = Vec::new();
        let meta =
            http_fetch_to_writer(&url, &FetchOptions::default(), false, &mut written).unwrap();
        assert_eq!(meta.bytes, 5);
        assert_eq!(written, b"hello");
        assert_eq!(server.join().unwrap(), 2);
    }
    #[test]
    fn reset_retries_stay_bounded() {
        // 리셋 2회: 3번째 시도 없음
        let (url, server) = serve_loopback_http(2, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let error = http_fetch(&url, &FetchOptions::default(), false).unwrap_err();
        assert!(error.starts_with("HTTP request to "), "{error}");
        assert!(
            error.contains("connection reset before any response on both attempts")
                && error.contains("retried once"),
            "{error}"
        );
        // 응답 대기 서버 해제 연결 (집계 +1)
        let _ =
            std::net::TcpStream::connect(url.trim_start_matches("http://").trim_end_matches('/'));
        assert_eq!(server.join().unwrap(), 3);
    }
    // 최대 timeoutMs ----------------------------------------------------------
    #[test]
    fn max_timeout_ms_does_not_overflow_deadline() {
        let (url, server) = serve_loopback_http(0, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let opts = FetchOptions {
            timeout_ms: u64::MAX,
            ..FetchOptions::default()
        };
        let page = http_fetch(&url, &opts, false).unwrap();
        assert_eq!(page.body_text(), "hello");
        server.join().unwrap();
    }
}

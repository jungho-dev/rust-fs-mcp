//! wreq_transport.rs
//! core::web::wreq_transport
//!
//! Browser-emulation HTTP transport backed by wreq/wreq-util behind the web HTTP API.
//! Owns the cached tokio runtime, shared in-memory cookie jar, pinned client cache, per-hop
//! SSRF redirect loop, body cap, proxy bypass, identity retry, and sanitized error mapping.
//!

// BoringSSL(btls-sys)이 MinGW 에서 pthread 백엔드를 쓰므로 gnu/gnullvm 링크에 -lpthread 를 붙인다.
#[cfg(all(target_os = "windows", target_env = "gnu"))]
#[link(name = "pthread")]
unsafe extern "C" {}

use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error as StdError;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use futures_util::future::{Either, select};
use wreq::header::HeaderValue;
use wreq::redirect::Policy as RedirectPolicy;
use wreq::retry::Policy as RetryPolicy;
use wreq::{Client, NoProxy, Proxy};
use wreq_util::{Emulation as UtilEmulation, Platform};

use super::dial::{DIALER, DialTerms};
use super::http::{
    BodySink, FetchMeta, FetchOptions, FetchWatch, FetchedPage, LoopbackScope, MAX_ALLOWED_BYTES,
    MAX_RESET_RETRIES, UrlParts, agent_cache_key, body_limit_error, classify_detail,
    redirect_target, remaining_budget, resolve_and_check, sanitize_detail,
};
use super::profile::{HeaderSource, Profile, ResolvedHeaders, profile_headers, resolve_headers};

// 1. Transport config / runtime / shared state --------------------------------
#[derive(Clone, Debug)]
pub(super) struct TransportConfig {
    pub profile: Profile,
    pub proxy: Option<String>,
    pub identity_retry: bool,
}
impl TransportConfig {
    fn from_settings() -> Self {
        let web = &crate::core::config::settings::settings().web;
        Self {
            profile: Profile::parse(&web.profile),
            proxy: web
                .proxy
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string),
            identity_retry: web.identity_retry,
        }
    }
}
pub(super) fn uses_proxy() -> bool {
    TransportConfig::from_settings().proxy.is_some()
}
static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
fn runtime() -> &'static tokio::runtime::Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("web transport runtime")
    })
}
static COOKIE_JAR: OnceLock<Arc<wreq::cookie::Jar>> = OnceLock::new();
fn shared_cookie_jar() -> Arc<wreq::cookie::Jar> {
    COOKIE_JAR
        .get_or_init(|| Arc::new(wreq::cookie::Jar::default()))
        .clone()
}

// 2. Client cache -------------------------------------------------------------
static CLIENT_CACHE: OnceLock<Mutex<ClientCache>> = OnceLock::new();
const FIRST_TLS_WAIT: Duration = Duration::from_secs(3);
const MAX_CACHED_CLIENTS: usize = 32;
#[derive(Default)]
struct ClientCache {
    clients: HashMap<String, Client>,
    order: VecDeque<String>,
}
fn lock_client_cache() -> std::sync::MutexGuard<'static, ClientCache> {
    CLIENT_CACHE
        .get_or_init(|| Mutex::new(ClientCache::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
fn client_cache_key(
    config: &TransportConfig,
    profile: Profile,
    parts: &UrlParts,
    addrs: &[SocketAddr],
) -> String {
    format!(
        "{}|{}|{}|{}",
        profile.key(),
        if config.identity_retry {
            "retry"
        } else {
            "single"
        },
        config.proxy.as_deref().unwrap_or(""),
        agent_cache_key(parts, addrs)
    )
}
fn build_client(
    config: &TransportConfig,
    profile: Profile,
    parts: &UrlParts,
    addrs: &[SocketAddr],
) -> Result<Client, String> {
    let mut builder = Client::builder()
        .retry(RetryPolicy::never())
        .redirect(RedirectPolicy::none())
        .cookie_provider(shared_cookie_jar())
        .no_proxy();
    if let Some(proxy_url) = config.proxy.as_deref() {
        let proxy = Proxy::all(proxy_url).map_err(|error| {
            format!(
                "Invalid web proxy URL: {}",
                sanitize_detail(&error.to_string())
            )
        })?;
        let proxy = proxy.no_proxy(NoProxy::from_string("127.0.0.1,localhost,::1"));
        builder = builder.proxy(proxy);
    }
    if !addrs.is_empty() {
        builder = builder.resolve_to_addrs(parts.host.clone(), addrs.to_vec());
    }
    let emulation = UtilEmulation::builder()
        .profile(profile.util())
        .platform(Platform::Windows)
        .http2(true)
        .headers(false)
        .build();
    builder.emulation(emulation).build().map_err(|error| {
        format!(
            "Failed to build web transport client: {}",
            sanitize_detail(&error.to_string())
        )
    })
}
fn cached_client(
    config: &TransportConfig,
    profile: Profile,
    parts: &UrlParts,
    addrs: &[SocketAddr],
) -> Result<Client, String> {
    let key = client_cache_key(config, profile, parts, addrs);
    {
        let cache = lock_client_cache();
        if let Some(client) = cache.clients.get(&key) {
            return Ok(client.clone());
        }
    }
    let client = build_client(config, profile, parts, addrs)?;
    let mut cache = lock_client_cache();
    if !cache.clients.contains_key(&key) {
        if cache.clients.len() >= MAX_CACHED_CLIENTS
            && let Some(evicted) = cache.order.pop_front()
        {
            cache.clients.remove(&evicted);
        }
        cache.order.push_back(key.clone());
        cache.clients.insert(key, client.clone());
    }
    Ok(client)
}

// 3. Public transport entry points --------------------------------------------
pub(super) fn http_fetch(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchedPage, String> {
    let config = TransportConfig::from_settings();
    run_watched(
        opts.timeout_ms,
        fetch_page(url, opts, allow_private, &config),
    )
}
pub(super) fn http_post_form(
    url: &str,
    form: &str,
    referer: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchedPage, String> {
    let config = TransportConfig::from_settings();
    run_watched(
        opts.timeout_ms,
        post_form_page(url, form, referer, opts, allow_private, &config),
    )
}
pub(super) fn http_fetch_to_writer(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    writer: &mut dyn io::Write,
) -> Result<FetchMeta, String> {
    let config = TransportConfig::from_settings();
    run_watched(
        opts.timeout_ms,
        fetch_to_writer_page(url, opts, allow_private, &config, writer),
    )
}
// 취소·만료 시 future 를 버려 요청을 중단한다.
fn run_watched<T>(
    timeout_ms: u64,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let watch = FetchWatch::start(timeout_ms);
    runtime().block_on(async {
        let expiry = async {
            loop {
                match watch.wait_slice() {
                    Ok(slice) => tokio::time::sleep(slice).await,
                    Err(error) => return error,
                }
            }
        };
        match select(std::pin::pin!(work), std::pin::pin!(expiry)).await {
            Either::Left((Ok(value), _)) => Ok(value),
            // 만료와 겹친 하위 오류는 제한 시간 오류로 통일
            Either::Left((Err(error), _)) => watch.wait_slice().and(Err(error)),
            Either::Right((error, _)) => Err(error),
        }
    })
}

// 4. Fetch pipeline -----------------------------------------------------------
async fn fetch_page(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
) -> Result<FetchedPage, String> {
    let deadline = Instant::now().checked_add(Duration::from_millis(opts.timeout_ms));
    let resolved = resolve_headers(config.profile, Some(opts.user_agent.as_str()))?;
    let first = fetch_page_once(url, opts, allow_private, config, &resolved, deadline).await?;
    if first.status == 403
        && first.challenge.is_none()
        && resolved.source == HeaderSource::Profile
        && config.identity_retry
    {
        let retry_resolved = profile_headers(resolved.profile.alternate());
        if let Ok(retried) =
            fetch_page_once(url, opts, allow_private, config, &retry_resolved, deadline).await
        {
            return Ok(retried);
        }
    }
    Ok(first)
}
async fn fetch_page_once(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
    resolved: &ResolvedHeaders,
    deadline: Option<Instant>,
) -> Result<FetchedPage, String> {
    let (response, final_url) =
        fetch_final(url, opts, allow_private, config, resolved, deadline).await?;
    read_page(response, final_url, opts.max_bytes).await
}
async fn post_form_page(
    url: &str,
    form: &str,
    referer: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
) -> Result<FetchedPage, String> {
    let (parts, addrs) = resolve_off_thread(url, allow_private).await?;
    let (parts, addrs) = dial_off_thread(url, parts, addrs, config, opts).await?;
    let pin = DIALER.hold_pin(&parts);
    let resolved = resolve_headers(config.profile, Some(opts.user_agent.as_str()))?;
    let client = cached_client(config, resolved.profile, &parts, &addrs)?;
    let mut headers = resolved.headers.clone();
    headers.insert(
        "content-type",
        HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    let referer_value =
        HeaderValue::from_str(referer).map_err(|_| "Invalid Referer header value".to_string())?;
    headers.insert("referer", referer_value);
    let deadline = Instant::now().checked_add(Duration::from_millis(opts.timeout_ms));
    let remaining = remaining_budget(deadline, opts.timeout_ms)?;
    let mut builder = client
        .post(&parts.uri)
        .headers(headers)
        .default_headers(false)
        .body(form.to_string());
    if let Some(remaining) = remaining {
        builder = builder.timeout(remaining);
    }
    let response = send_after_first_tls(builder)
        .await
        .map_err(|error| classify_wreq_error(url, &error))?;
    pin.keep_pin();
    read_page(response, url.to_string(), opts.max_bytes).await
}
async fn fetch_final(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
    resolved: &ResolvedHeaders,
    deadline: Option<Instant>,
) -> Result<(wreq::Response, String), String> {
    let mut current = url.trim().to_string();
    let mut redirects = 0u32;
    let mut visited: HashSet<String> = HashSet::new();
    let mut scope = LoopbackScope::default();
    loop {
        if !visited.insert(current.clone()) {
            return Err(format!(
                "Too many HTTP redirects (> {})",
                opts.max_redirects
            ));
        }
        let response = fetch_hop(
            &current,
            opts,
            allow_private,
            config,
            resolved,
            deadline,
            &mut scope,
        )
        .await?;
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
        // 쿠키가 바뀐 뒤의 재방문은 반복이 아님
        if response.headers().contains_key("set-cookie") {
            visited.clear();
        }
        current = target;
        redirects += 1;
    }
}
// 블로킹 DNS 조회를 분리해 제한 시간·취소가 바로 먹게 한다.
async fn resolve_off_thread(
    url: &str,
    allow_private: bool,
) -> Result<(UrlParts, Vec<SocketAddr>), String> {
    let url = url.to_string();
    tokio::task::spawn_blocking(move || resolve_and_check(&url, allow_private))
        .await
        .map_err(|error| format!("Failed to resolve the host: {error}"))?
}
// 프록시를 거치는 요청은 대상에 직접 연결하지 않으므로 확인 없음
async fn dial_off_thread(
    url: &str,
    parts: UrlParts,
    mut addrs: Vec<SocketAddr>,
    config: &TransportConfig,
    opts: &FetchOptions,
) -> Result<(UrlParts, Vec<SocketAddr>), String> {
    if config.proxy.is_some() {
        // DNS 순서와 무관한 클라이언트 캐시 키
        addrs.sort();
        return Ok((parts, addrs));
    }
    let url = url.to_string();
    let terms = DialTerms::from(opts);
    tokio::task::spawn_blocking(move || {
        let addrs = DIALER.choose_address(&url, &parts, addrs, terms)?;
        Ok((parts, addrs))
    })
    .await
    .map_err(|error| format!("Failed to reach the host: {error}"))?
}
// BoringSSL의 정적 잠금(winpthreads)은 첫 사용이 여러 스레드에서 겹치면 abort로 서버 전체를 끝낸다.
// 첫 연결 하나가 끝날 때까지 나머지는 기다리되, 응답 없는 첫 호스트에 묶이지 않게 상한을 둔다.
async fn send_after_first_tls(
    builder: wreq::RequestBuilder,
) -> Result<wreq::Response, wreq::Error> {
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    static READY: AtomicBool = AtomicBool::new(false);
    if READY.load(Ordering::Acquire) {
        return builder.send().await;
    }
    let turn = tokio::time::timeout(FIRST_TLS_WAIT, TURN.lock()).await;
    if READY.load(Ordering::Acquire) {
        drop(turn);
        return builder.send().await;
    }
    let outcome = builder.send().await;
    READY.store(true, Ordering::Release);
    outcome
}
async fn fetch_hop(
    current: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
    resolved: &ResolvedHeaders,
    deadline: Option<Instant>,
    scope: &mut LoopbackScope,
) -> Result<wreq::Response, String> {
    let (parts, addrs) = resolve_off_thread(current, allow_private).await?;
    scope.admit(&parts.host, &addrs)?;
    let (parts, addrs) = dial_off_thread(current, parts, addrs, config, opts).await?;
    let pin = DIALER.hold_pin(&parts);
    let client = cached_client(config, resolved.profile, &parts, &addrs)?;
    let mut resets = 0u32;
    loop {
        let remaining = remaining_budget(deadline, opts.timeout_ms)?;
        let mut builder = client
            .get(&parts.uri)
            .headers(resolved.headers.clone())
            .default_headers(false);
        if let Some(remaining) = remaining {
            builder = builder.timeout(remaining);
        }
        let outcome = send_after_first_tls(builder).await;
        match outcome {
            Err(error) if is_reset_error(&error) => {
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
            Err(error) => return Err(classify_wreq_error(current, &error)),
            Ok(response) => {
                pin.keep_pin();
                return Ok(response);
            }
        }
    }
}
async fn fetch_to_writer_page(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
    config: &TransportConfig,
    writer: &mut dyn io::Write,
) -> Result<FetchMeta, String> {
    let deadline = Instant::now().checked_add(Duration::from_millis(opts.timeout_ms));
    let resolved = resolve_headers(config.profile, Some(opts.user_agent.as_str()))?;
    let (response, final_url) =
        fetch_final(url, opts, allow_private, config, &resolved, deadline).await?;
    stream_body(response, final_url, opts.max_bytes, writer).await
}

// 5. Response reading / classification ----------------------------------------
async fn stream_body(
    response: wreq::Response,
    final_url: String,
    max_bytes: u64,
    writer: &mut dyn io::Write,
) -> Result<FetchMeta, String> {
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    let mut sink = BodySink::open(writer, max_bytes, &headers)?;
    let mut stream = std::pin::pin!(response.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| {
            body_limit_error(
                max_bytes.min(MAX_ALLOWED_BYTES),
                &sanitize_detail(&error.to_string()),
            )
        })?;
        sink.push(chunk.as_ref())?;
    }
    Ok(sink.finish(status, &headers, final_url))
}
async fn read_page(
    response: wreq::Response,
    final_url: String,
    max_bytes: u64,
) -> Result<FetchedPage, String> {
    let mut body = Vec::new();
    let meta = stream_body(response, final_url, max_bytes, &mut body).await?;
    Ok(FetchedPage {
        status: meta.status,
        content_type: meta.content_type,
        body,
        final_url: meta.final_url,
        challenge: meta.challenge,
    })
}
fn classify_wreq_error(url: &str, error: &wreq::Error) -> String {
    let hint = error.is_timeout() || error.is_connect() || error.is_dns();
    classify_detail(url, &error.to_string(), hint)
}
fn is_reset_error(error: &wreq::Error) -> bool {
    if error.is_connection_reset() {
        return true;
    }
    let mut source = StdError::source(error);
    while let Some(current) = source {
        if let Some(io_error) = current.downcast_ref::<io::Error>()
            && io_error.kind() == io::ErrorKind::ConnectionReset
        {
            return true;
        }
        let text = current.to_string().to_ascii_lowercase();
        if text.contains("connection reset")
            || text.contains("unexpected eof")
            || text.contains("connection closed before message completed")
        {
            return true;
        }
        source = current.source();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread::JoinHandle;

    const FIXTURE_TEXT: &str =
        "rust-fs-mcp wreq decompression fixture payload 0123456789 abcdefghijklmnopqrstuvwxyz";
    const GZIP_SMALL: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 43, 42, 45, 46, 209, 77, 43, 214, 205, 77, 46, 80, 40,
        47, 74, 45, 84, 72, 73, 77, 206, 207, 45, 40, 74, 45, 46, 206, 204, 207, 83, 72, 203, 172,
        40, 41, 45, 74, 85, 40, 72, 172, 204, 201, 79, 76, 81, 48, 48, 52, 50, 54, 49, 53, 51, 183,
        176, 84, 72, 76, 74, 78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44,
        42, 46, 41, 45, 43, 175, 168, 172, 2, 0, 160, 109, 204, 140, 84, 0, 0, 0,
    ];
    const DEFLATE_SMALL: &[u8] = &[
        120, 156, 43, 42, 45, 46, 209, 77, 43, 214, 205, 77, 46, 80, 40, 47, 74, 45, 84, 72, 73,
        77, 206, 207, 45, 40, 74, 45, 46, 206, 204, 207, 83, 72, 203, 172, 40, 41, 45, 74, 85, 40,
        72, 172, 204, 201, 79, 76, 81, 48, 48, 52, 50, 54, 49, 53, 51, 183, 176, 84, 72, 76, 74,
        78, 73, 77, 75, 207, 200, 204, 202, 206, 201, 205, 203, 47, 40, 44, 42, 46, 41, 45, 43,
        175, 168, 172, 2, 0, 37, 35, 31, 89,
    ];
    const BROTLI_SMALL: &[u8] = &[
        27, 83, 0, 0, 100, 220, 92, 170, 132, 194, 118, 209, 22, 17, 145, 63, 5, 18, 9, 170, 0,
        207, 220, 74, 133, 188, 64, 71, 34, 24, 153, 37, 64, 89, 91, 113, 53, 107, 203, 12, 68,
        244, 145, 106, 150, 117, 219, 143, 243, 186, 159, 23, 32, 76, 40, 227, 66, 42, 109, 172,
        243, 33, 166, 92, 106, 235, 99, 126, 63,
    ];
    const ZSTD_SMALL: &[u8] = &[
        40, 181, 47, 253, 32, 84, 161, 2, 0, 114, 117, 115, 116, 45, 102, 115, 45, 109, 99, 112,
        32, 119, 114, 101, 113, 32, 100, 101, 99, 111, 109, 112, 114, 101, 115, 115, 105, 111, 110,
        32, 102, 105, 120, 116, 117, 114, 101, 32, 112, 97, 121, 108, 111, 97, 100, 32, 48, 49, 50,
        51, 52, 53, 54, 55, 56, 57, 32, 97, 98, 99, 100, 101, 102, 103, 104, 105, 106, 107, 108,
        109, 110, 111, 112, 113, 114, 115, 116, 117, 118, 119, 120, 121, 122,
    ];
    const GZIP_BIG: &[u8] = &[
        31, 139, 8, 0, 0, 0, 0, 0, 0, 10, 237, 193, 49, 1, 0, 0, 0, 194, 160, 108, 235, 95, 202,
        20, 126, 64, 0, 0, 0, 0, 192, 221, 0, 190, 123, 26, 19, 136, 19, 0, 0,
    ];

    fn test_config(identity_retry: bool) -> TransportConfig {
        TransportConfig {
            profile: Profile::Chrome149,
            proxy: None,
            identity_retry,
        }
    }
    fn text_response(status: &str, content_type: &str, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }
    fn redirect_response(location: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .into_bytes()
    }
    fn compressed_response(encoding: &str, body: &[u8]) -> Vec<u8> {
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        response.extend_from_slice(body);
        response
    }
    fn serve<F>(max_requests: usize, respond: F) -> (String, JoinHandle<Vec<String>>)
    where
        F: Fn(usize, &str) -> Vec<u8> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/");
        listener.set_nonblocking(true).unwrap();
        let handle = std::thread::spawn(move || {
            let mut requests = Vec::new();
            let started = Instant::now();
            let mut idle_since: Option<Instant> = None;
            while requests.len() < max_requests {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        idle_since = None;
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .unwrap();
                        let mut buffer = Vec::new();
                        let mut chunk = [0u8; 4096];
                        let mut header_end = None;
                        loop {
                            match stream.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(read) => {
                                    buffer.extend_from_slice(&chunk[..read]);
                                    if header_end.is_none()
                                        && let Some(position) =
                                            buffer.windows(4).position(|w| w == b"\r\n\r\n")
                                    {
                                        header_end = Some(position + 4);
                                    }
                                    if let Some(end) = header_end {
                                        let head = String::from_utf8_lossy(&buffer[..end]);
                                        let need = head
                                            .lines()
                                            .find_map(|line| {
                                                let lower = line.to_ascii_lowercase();
                                                lower.strip_prefix("content-length:").and_then(
                                                    |value| value.trim().parse::<usize>().ok(),
                                                )
                                            })
                                            .unwrap_or(0);
                                        if buffer.len() >= end + need {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        let request = String::from_utf8_lossy(&buffer).to_string();
                        let index = requests.len();
                        let response = respond(index, &request);
                        requests.push(request);
                        let _ = stream.write_all(&response);
                        let _ = stream.flush();
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        while matches!(stream.read(&mut chunk), Ok(read) if read > 0) {}
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if requests.is_empty() {
                            if started.elapsed() > Duration::from_secs(5) {
                                break;
                            }
                        } else {
                            let idle = *idle_since.get_or_insert_with(Instant::now);
                            if idle.elapsed() > Duration::from_millis(400) {
                                break;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            requests
        });
        (url, handle)
    }

    fn chunked_response(chunks: &[&[u8]]) -> Vec<u8> {
        let mut response = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for chunk in chunks {
            response.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            response.extend_from_slice(chunk);
            response.extend_from_slice(b"\r\n");
        }
        response.extend_from_slice(b"0\r\n\r\n");
        response
    }

    fn serve_chunked_abort_probe(first_chunk: Vec<u8>) -> (String, JoinHandle<bool>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut buffer = [0u8; 4096];
            let mut request = Vec::new();
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(read) => {
                        request.extend_from_slice(&buffer[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                }
            }
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                first_chunk.len()
            )
            .into_bytes();
            response.extend_from_slice(&first_chunk);
            response.extend_from_slice(b"\r\n");
            let _ = stream.write_all(&response);
            let _ = stream.flush();
            match stream.read(&mut buffer) {
                Ok(0) => true,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::BrokenPipe
                    ) =>
                {
                    true
                }
                _ => false,
            }
        });
        (url, handle)
    }

    #[test]
    fn profile_headers_are_sent_by_default() {
        let (url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "ok"));
        let page = runtime()
            .block_on(fetch_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(false),
            ))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body_text(), "ok");
        let request = requests[0].to_ascii_lowercase();
        assert!(
            request.contains("user-agent: mozilla/5.0 (windows nt 10.0; win64; x64) applewebkit/537.36 (khtml, like gecko) chrome/149.0.0.0 safari/537.36"),
            "{request}"
        );
        assert!(
            request.contains("sec-ch-ua: \"google chrome\";v=\"149\""),
            "{request}"
        );
        assert!(request.contains("sec-ch-ua-mobile: ?0"), "{request}");
        assert!(
            request.contains("sec-ch-ua-platform: \"windows\""),
            "{request}"
        );
        assert!(
            request.contains("accept-language: en-us,en;q=0.9"),
            "{request}"
        );
        assert!(
            request.contains("accept-encoding: gzip, deflate, br, zstd"),
            "{request}"
        );
        assert!(
            request.contains("upgrade-insecure-requests: 1"),
            "{request}"
        );
        assert!(request.contains("sec-fetch-mode: navigate"), "{request}");
        assert_eq!(request.matches("accept-language:").count(), 1, "{request}");
        assert_eq!(request.matches("user-agent:").count(), 1, "{request}");
    }

    #[test]
    fn custom_user_agent_drops_client_hints() {
        let (url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "ok"));
        let opts = FetchOptions {
            user_agent: "MyCustomAgent/2.0".into(),
            ..FetchOptions::default()
        };
        let page = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 200);
        let request = requests[0].to_ascii_lowercase();
        assert!(
            request.contains("user-agent: mycustomagent/2.0"),
            "{request}"
        );
        assert!(!request.contains("sec-ch-ua"), "{request}");
        assert!(
            request.contains("accept-language: en-us,en;q=0.9"),
            "{request}"
        );
    }

    #[test]
    fn custom_chrome_major_sends_matching_hints() {
        let agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/148.0.7000.10 Safari/537.36";
        let (url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "ok"));
        let opts = FetchOptions {
            user_agent: agent.into(),
            ..FetchOptions::default()
        };
        let page = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 200);
        let request = requests[0].to_ascii_lowercase();
        assert!(request.contains("chrome/148.0.7000.10"), "{request}");
        assert!(request.contains("v=\"148\""), "{request}");
        assert!(!request.contains("v=\"149\""), "{request}");
    }

    #[test]
    fn cookie_replay_shares_jar_across_calls() {
        let (url, server) = serve(2, |index, _| {
            if index == 0 {
                b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nSet-Cookie: s4jar=alpha123; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec()
            } else {
                text_response("200 OK", "text/plain", "again")
            }
        });
        let config = test_config(false);
        let first = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        let second = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(first.body_text(), "ok");
        assert_eq!(second.body_text(), "again");
        let first_request = requests[0].to_ascii_lowercase();
        let second_request = requests[1].to_ascii_lowercase();
        assert!(!first_request.contains("s4jar=alpha123"), "{first_request}");
        assert!(
            second_request.contains("cookie:") && second_request.contains("s4jar=alpha123"),
            "{second_request}"
        );
    }

    #[test]
    fn decodes_compressed_responses_within_cap() {
        let (url, server) = serve(4, |index, _| match index {
            0 => compressed_response("gzip", GZIP_SMALL),
            1 => compressed_response("deflate", DEFLATE_SMALL),
            2 => compressed_response("br", BROTLI_SMALL),
            3 => compressed_response("zstd", ZSTD_SMALL),
            _ => text_response("500 Internal Server Error", "text/plain", "unexpected"),
        });
        let config = test_config(false);
        for encoding in ["gzip", "deflate", "br", "zstd"] {
            let page = runtime()
                .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
                .unwrap();
            assert_eq!(page.status, 200, "{encoding}");
            assert_eq!(page.body_text(), FIXTURE_TEXT, "{encoding}");
        }
        server.join().unwrap();
    }

    #[test]
    fn decompressed_body_cap_is_enforced() {
        let (url, server) = serve(3, |index, _| match index {
            0 => compressed_response("gzip", GZIP_BIG),
            _ => compressed_response("gzip", GZIP_SMALL),
        });
        let config = test_config(false);
        let over = FetchOptions {
            max_bytes: 1024,
            ..FetchOptions::default()
        };
        let error = runtime()
            .block_on(fetch_page(&url, &over, false, &config))
            .unwrap_err();
        assert!(error.contains("maxBytes"), "{error}");
        let exact = FetchOptions {
            max_bytes: 84,
            ..FetchOptions::default()
        };
        let page = runtime()
            .block_on(fetch_page(&url, &exact, false, &config))
            .unwrap();
        assert_eq!(page.body.len(), 84);
        let under = FetchOptions {
            max_bytes: 83,
            ..FetchOptions::default()
        };
        let error = runtime()
            .block_on(fetch_page(&url, &under, false, &config))
            .unwrap_err();
        assert!(error.contains("maxBytes"), "{error}");
        server.join().unwrap();
    }

    #[test]
    fn redirect_to_private_hop_is_rejected() {
        for location in [
            "http://10.0.0.1/admin",
            "//169.254.169.254/latest/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            let location = location.to_string();
            let target = location.clone();
            let (url, server) = serve(1, move |_, _| redirect_response(&target));
            let error = runtime()
                .block_on(fetch_page(
                    &url,
                    &FetchOptions::default(),
                    false,
                    &test_config(false),
                ))
                .unwrap_err();
            server.join().unwrap();
            assert!(
                error.contains("Blocked non-public address"),
                "{location}: {error}"
            );
        }
    }

    #[test]
    fn differential_urls_are_rejected_before_connecting() {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_addr = target.local_addr().unwrap();
        let config = test_config(false);
        for url in [
            "http://192.168.1.1:8080\\@example.com/".to_string(),
            format!("http://{target_addr}\\@example.com/"),
            format!("http://LOCALHOST:{}\\@example.com/", target_addr.port()),
            format!("http://LOCALHOST:{}/a b", target_addr.port()),
            "http://bücher.example/".to_string(),
            "http://LOCALHOST%20/".to_string(),
        ] {
            let error = runtime()
                .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
                .unwrap_err();
            assert!(error.contains("Invalid URL"), "{url}: {error}");
            assert!(
                matches!(
                    target.accept(),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock
                ),
                "{url} reached the target listener"
            );
        }

        let location = format!("http://{target_addr}\\@example.com/");
        let target_location = location.clone();
        let (url, server) = serve(1, move |_, _| redirect_response(&target_location));
        let error = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap_err();
        server.join().unwrap();
        assert!(error.contains("Invalid URL"), "{location}: {error}");
        assert!(
            matches!(
                target.accept(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ),
            "differential redirect target reached the target listener"
        );
    }

    #[test]
    fn mixed_case_localhost_guard_and_pin_reach_loopback() {
        let (url, server) = serve(2, |_, _| text_response("200 OK", "text/plain", "mixed"));
        let port = url
            .trim_end_matches('/')
            .rsplit(':')
            .next()
            .unwrap()
            .parse::<u16>()
            .unwrap();
        let config = test_config(false);
        for (url, expected_host) in [
            (format!("http://LOCALHOST:{port}/"), "localhost"),
            (format!("http://LOCALHOST.:{port}/"), "localhost."),
        ] {
            let (parts, addrs) = crate::core::web::http::resolve_and_check(&url, false).unwrap();
            assert_eq!(parts.host, expected_host, "{url}");
            assert_eq!(parts.uri.host(), Some(expected_host), "{url}");
            assert_eq!(
                parts.uri.to_string(),
                format!("http://{expected_host}:{port}/"),
                "{url}"
            );
            assert!(
                addrs.iter().all(|addr| addr.ip().is_loopback()),
                "{url} pinned non-loopback addrs: {addrs:?}"
            );
            let page = runtime()
                .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
                .unwrap();
            assert_eq!(page.status, 200, "{url}");
            assert_eq!(page.body_text(), "mixed", "{url}");
        }
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 2);
        for (request, host) in requests.iter().zip(["localhost", "localhost."]) {
            let request = request.to_ascii_lowercase();
            assert!(
                request.contains(&format!("host: {host}:{port}")),
                "{request}"
            );
        }
    }

    #[test]
    fn redirect_chain_follows_and_loop_is_detected() {
        let (url, server) = serve(2, |index, _| match index {
            0 => redirect_response("/next"),
            1 => text_response("200 OK", "text/plain", "final"),
            _ => text_response("500 Internal Server Error", "text/plain", "unexpected"),
        });
        let config = test_config(false);
        let page = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body_text(), "final");
        assert!(page.final_url.ends_with("/next"), "{}", page.final_url);
        server.join().unwrap();

        let (loop_url, loop_server) = serve(2, |_, _| redirect_response("/"));
        let error = runtime()
            .block_on(fetch_page(
                &loop_url,
                &FetchOptions::default(),
                false,
                &config,
            ))
            .unwrap_err();
        let requests = loop_server.join().unwrap();
        assert!(error.contains("Too many HTTP redirects"), "{error}");
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn identity_retry_switches_profile_and_merges_cookies() {
        let (url, server) = serve(3, |index, _| {
            match index {
            0 => b"HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nSet-Cookie: s4early=1; Path=/\r\nContent-Length: 13\r\nConnection: close\r\n\r\nAccess denied".to_vec(),
            1 => b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nSet-Cookie: s4late=2; Path=/\r\nContent-Length: 7\r\nConnection: close\r\n\r\ngranted".to_vec(),
            _ => text_response("200 OK", "text/plain", "second"),
        }
        });
        let config = test_config(true);
        let first = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        assert_eq!(first.status, 200);
        assert_eq!(first.body_text(), "granted");
        let second = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        assert_eq!(second.status, 200);
        let requests = server.join().unwrap();
        assert_eq!(requests.len(), 3);
        let first_request = requests[0].to_ascii_lowercase();
        let retry_request = requests[1].to_ascii_lowercase();
        let third_request = requests[2].to_ascii_lowercase();
        assert!(
            first_request.contains("chrome/149.0.0.0"),
            "{first_request}"
        );
        assert!(
            first_request.contains("sec-ch-ua-platform"),
            "{first_request}"
        );
        assert!(
            retry_request.contains("chrome/148.0.0.0"),
            "{retry_request}"
        );
        assert!(retry_request.contains("v=\"148\""), "{retry_request}");
        assert!(!retry_request.contains("v=\"149\""), "{retry_request}");
        assert!(
            retry_request.contains("cookie:") && retry_request.contains("s4early=1"),
            "{retry_request}"
        );
        assert!(third_request.contains("s4early=1"), "{third_request}");
        assert!(third_request.contains("s4late=2"), "{third_request}");
    }

    #[test]
    fn identity_retry_skips_challenges_custom_agents_and_disabled_config() {
        let (url, server) = serve(2, |index, _| {
            match index {
            0 => b"HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\ncf-mitigated: challenge\r\nContent-Type: text/html\r\nContent-Length: 4\r\nConnection: close\r\n\r\npage".to_vec(),
            _ => text_response("200 OK", "text/plain", "retried"),
        }
        });
        let config = test_config(true);
        let page = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 403);
        assert_eq!(page.challenge, Some(crate::core::web::CLOUDFLARE_CHALLENGE));
        assert_eq!(requests.len(), 1);

        let (url, server) = serve(2, |index, _| match index {
            0 => text_response("403 Forbidden", "text/plain", "denied"),
            _ => text_response("200 OK", "text/plain", "retried"),
        });
        let opts = FetchOptions {
            user_agent: "MyCustomAgent/2.0".into(),
            ..FetchOptions::default()
        };
        let page = runtime()
            .block_on(fetch_page(&url, &opts, false, &config))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 403);
        assert_eq!(requests.len(), 1);
        assert!(requests[0].contains("MyCustomAgent/2.0"));

        let (url, server) = serve(2, |index, _| match index {
            0 => text_response("403 Forbidden", "text/plain", "denied"),
            _ => text_response("200 OK", "text/plain", "retried"),
        });
        let page = runtime()
            .block_on(fetch_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(false),
            ))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(page.status, 403);
        assert_eq!(requests.len(), 1);
    }

    #[test]
    fn writer_caps_body_and_copies_stream() {
        let (url, server) = serve(3, |index, _| match index {
            0 => {
                let body = "x".repeat(4096);
                text_response("200 OK", "text/plain", &body)
            }
            1 => {
                let body = "y".repeat(4096);
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(body.as_bytes());
                response.extend_from_slice(b"\r\n0\r\n\r\n");
                response
            }
            _ => text_response("200 OK", "text/plain", "hello"),
        });
        let opts = FetchOptions {
            max_bytes: 1024,
            ..FetchOptions::default()
        };
        let config = test_config(false);
        let mut written = Vec::new();
        let error = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &opts,
                false,
                &config,
                &mut written,
            ))
            .unwrap_err();
        assert!(error.contains("maxBytes"), "{error}");
        assert!(written.is_empty(), "{written:?}");
        let mut written = Vec::new();
        let error = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &opts,
                false,
                &config,
                &mut written,
            ))
            .unwrap_err();
        assert!(error.contains("maxBytes"), "{error}");
        assert!(written.len() <= 1024);
        let mut written = Vec::new();
        let meta = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &FetchOptions::default(),
                false,
                &config,
                &mut written,
            ))
            .unwrap();
        assert_eq!(meta.bytes, 5);
        assert_eq!(written, b"hello");
        server.join().unwrap();
    }

    #[test]
    fn writer_does_not_retry_identity_on_403() {
        let (url, server) = serve(2, |index, _| match index {
            0 => text_response("403 Forbidden", "text/plain", "denied"),
            _ => text_response("200 OK", "text/plain", "retried"),
        });
        let mut written = Vec::new();
        let meta = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(true),
                &mut written,
            ))
            .unwrap();
        let requests = server.join().unwrap();
        assert_eq!(meta.status, 403);
        assert_eq!(written, b"denied");
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("chrome/149.0.0.0"),
            "{}",
            requests[0]
        );
    }
    #[test]
    fn reset_before_response_retries_once() {
        let (url, server) = crate::core::web::serve_loopback_http(1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let page = runtime()
            .block_on(fetch_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(false),
            ))
            .unwrap();
        assert_eq!(page.body_text(), "hello");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn reset_retries_stay_bounded() {
        let (url, server) = crate::core::web::serve_loopback_http(2, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let error = runtime()
            .block_on(fetch_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(false),
            ))
            .unwrap_err();
        assert!(error.starts_with("HTTP request to "), "{error}");
        assert!(
            error.contains("connection reset before any response on both attempts")
                && error.contains("retried once"),
            "{error}"
        );
        let _ =
            std::net::TcpStream::connect(url.trim_start_matches("http://").trim_end_matches('/'));
        assert_eq!(server.join().unwrap(), 3);
    }

    #[test]
    fn writer_retries_reset_once() {
        let (url, server) = crate::core::web::serve_loopback_http(1, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });
        let mut written = Vec::new();
        let meta = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &FetchOptions::default(),
                false,
                &test_config(false),
                &mut written,
            ))
            .unwrap();
        assert_eq!(meta.bytes, 5);
        assert_eq!(written, b"hello");
        assert_eq!(server.join().unwrap(), 2);
    }

    #[test]
    fn loopback_target_bypasses_configured_proxy() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy_listener.set_nonblocking(true).unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let (url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "direct"));
        let config = TransportConfig {
            profile: Profile::Chrome149,
            proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
            identity_retry: false,
        };
        let page = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        assert_eq!(page.body_text(), "direct");
        server.join().unwrap();
        assert!(
            matches!(
                proxy_listener.accept(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ),
            "loopback target was proxied"
        );
    }

    #[test]
    fn private_target_rejected_with_proxy_configured() {
        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        proxy_listener.set_nonblocking(true).unwrap();
        let proxy_port = proxy_listener.local_addr().unwrap().port();
        let config = TransportConfig {
            profile: Profile::Chrome149,
            proxy: Some(format!("http://127.0.0.1:{proxy_port}")),
            identity_retry: false,
        };
        for url in [
            "http://10.0.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::ffff:127.0.0.1]/",
        ] {
            let error = runtime()
                .block_on(fetch_page(url, &FetchOptions::default(), false, &config))
                .unwrap_err();
            assert!(
                error.contains("Blocked non-public address"),
                "{url}: {error}"
            );
        }
        assert!(
            matches!(
                proxy_listener.accept(),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock
            ),
            "private target reached the proxy listener"
        );
    }

    #[test]
    fn total_timeout_budget_aborts_slow_hop() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{addr}/");
        let handle = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            let started = Instant::now();
            loop {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut buffer = [0u8; 1024];
                        let _ = stream.read(&mut buffer);
                        while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
                        break;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        if started.elapsed() > Duration::from_secs(5) {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        let opts = FetchOptions {
            timeout_ms: 120,
            ..FetchOptions::default()
        };
        let started = Instant::now();
        let error = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap_err();
        let elapsed = started.elapsed();
        handle.join().unwrap();
        assert!(elapsed < Duration::from_secs(2), "{elapsed:?}");
        assert!(
            error.contains("timed out")
                || error.contains("timeout")
                || error.contains("could not establish"),
            "{error}"
        );
    }

    #[test]
    fn dns_pin_override_routes_fake_host_to_pinned_loopback() {
        let (base_url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "pinned"));
        let addr: SocketAddr = base_url
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .parse()
            .unwrap();
        let parts =
            crate::core::web::http::parse_url(&format!("http://PINNED.INVALID:{}/", addr.port()))
                .unwrap();
        assert_eq!(parts.host, "pinned.invalid");
        assert_eq!(parts.uri.host(), Some("pinned.invalid"));
        assert_eq!(
            parts.uri.to_string(),
            format!("http://pinned.invalid:{}/", addr.port())
        );
        let addrs = vec![addr];
        let config = test_config(false);
        let client = cached_client(&config, Profile::Chrome149, &parts, &addrs).unwrap();
        let headers = profile_headers(Profile::Chrome149).headers;
        let response = runtime()
            .block_on(async {
                client
                    .get(&parts.uri)
                    .headers(headers)
                    .default_headers(false)
                    .send()
                    .await
            })
            .unwrap();
        let body = runtime().block_on(response.bytes()).unwrap();
        assert_eq!(body.as_ref(), b"pinned");
        let requests = server.join().unwrap();
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("host: pinned.invalid")
        );
    }

    #[test]
    fn closed_remembered_address_gives_way_to_another() {
        let host = "stale-wreq.test";
        let (url, parts, addrs, server) = crate::core::web::http::host_with_stale_address(host);
        let config = test_config(false);
        let client = cached_client(&config, config.profile, &parts, &addrs).unwrap();
        let request = client.get(&url).timeout(Duration::from_secs(10));
        let response = runtime().block_on(request.send()).unwrap();
        assert_eq!(response.status().as_u16(), 200);
        server.join().unwrap();
    }
    #[test]
    fn client_cache_keys_include_pins_and_config() {
        let parts = crate::core::web::http::parse_url("http://example.test/").unwrap();
        let first: Vec<SocketAddr> = vec!["127.0.0.1:80".parse().unwrap()];
        let second: Vec<SocketAddr> = vec!["127.0.0.2:80".parse().unwrap()];
        let config = test_config(false);
        assert_ne!(
            client_cache_key(&config, Profile::Chrome149, &parts, &first),
            client_cache_key(&config, Profile::Chrome149, &parts, &second)
        );
        assert_ne!(
            client_cache_key(&config, Profile::Chrome149, &parts, &first),
            client_cache_key(&config, Profile::Chrome148, &parts, &first)
        );
        let proxy_config = TransportConfig {
            proxy: Some("http://127.0.0.1:9".into()),
            ..config.clone()
        };
        assert_ne!(
            client_cache_key(&config, Profile::Chrome149, &parts, &first),
            client_cache_key(&proxy_config, Profile::Chrome149, &parts, &first)
        );
        let retry_config = test_config(true);
        assert_ne!(
            client_cache_key(&config, Profile::Chrome149, &parts, &first),
            client_cache_key(&retry_config, Profile::Chrome149, &parts, &first)
        );
    }

    #[test]
    fn post_form_sends_form_body_and_profile_headers_without_following_redirects() {
        let (url, server) = serve(1, |_, _| text_response("200 OK", "text/plain", "posted"));
        let opts = FetchOptions::default();
        let page = runtime()
            .block_on(post_form_page(
                &url,
                "a=1&b=2",
                "http://example.test/",
                &opts,
                false,
                &test_config(false),
            ))
            .unwrap();
        assert_eq!(page.status, 200);
        assert_eq!(page.body_text(), "posted");
        let requests = server.join().unwrap();
        let request = &requests[0];
        let lowered = request.to_ascii_lowercase();
        assert!(request.starts_with("POST /"), "{request}");
        assert!(
            lowered.contains("content-type: application/x-www-form-urlencoded"),
            "{request}"
        );
        assert!(
            lowered.contains("referer: http://example.test/"),
            "{request}"
        );
        assert!(lowered.contains("chrome/149.0.0.0"), "{request}");
        assert!(request.ends_with("a=1&b=2"), "{request}");

        let (redirect_url, redirect_server) = serve(2, |_, _| redirect_response("/elsewhere"));
        let page = runtime()
            .block_on(post_form_page(
                &redirect_url,
                "a=1",
                "http://example.test/",
                &opts,
                false,
                &test_config(false),
            ))
            .unwrap();
        let requests = redirect_server.join().unwrap();
        assert_eq!(page.status, 302);
        assert_eq!(requests.len(), 1);

        // identity_retry 가 켜져 있어도 POST 는 자동 재시도하지 않는다(부작용 보호).
        let (reject_url, reject_server) = serve(2, |index, _| match index {
            0 => text_response("403 Forbidden", "text/plain", "denied"),
            _ => text_response("200 OK", "text/plain", "retried"),
        });
        let page = runtime()
            .block_on(post_form_page(
                &reject_url,
                "a=1",
                "http://example.test/",
                &opts,
                false,
                &test_config(true),
            ))
            .unwrap();
        let requests = reject_server.join().unwrap();
        assert_eq!(page.status, 403);
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .to_ascii_lowercase()
                .contains("chrome/149.0.0.0"),
            "{}",
            requests[0]
        );
    }

    #[test]
    fn errors_do_not_leak_cookie_header_or_url_credentials() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap();
        drop(listener);
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "dummy:dummy";
        let url = format!("http://{login}@{closed}/");
        let opts = FetchOptions {
            user_agent: "DummyAgent/9.9".into(),
            ..FetchOptions::default()
        };
        let error = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap_err();
        assert!(!error.contains(login), "{error}");
        assert!(!error.contains("DummyAgent"), "{error}");
        assert!(error.contains("http://***@"), "{error}");

        let (url, server) = serve(2, |index, _| {
            match index {
            0 => b"HTTP/1.1 200 OK\r\nSet-Cookie: s4leak=dummycookie; Path=/\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok".to_vec(),
            _ => {
                let body = "z".repeat(2048);
                text_response("200 OK", "text/plain", &body)
            }
        }
        });
        let config = test_config(false);
        let _ = runtime()
            .block_on(fetch_page(&url, &FetchOptions::default(), false, &config))
            .unwrap();
        let opts = FetchOptions {
            max_bytes: 1024,
            user_agent: "DummyAgent/9.9".into(),
            ..FetchOptions::default()
        };
        let error = runtime()
            .block_on(fetch_page(&url, &opts, false, &config))
            .unwrap_err();
        server.join().unwrap();
        assert!(error.contains("maxBytes"), "{error}");
        assert!(!error.contains("dummycookie"), "{error}");
        assert!(!error.contains("DummyAgent"), "{error}");
        assert_eq!(
            sanitize_detail(&format!(
                "proxy connect error: http://{login}@127.0.0.1:8080"
            )),
            "proxy connect error: http://***@127.0.0.1:8080"
        );

        let bad_proxy = TransportConfig {
            profile: Profile::Chrome149,
            proxy: Some(format!("http://{login}@[bad")),
            identity_retry: false,
        };
        let error = runtime()
            .block_on(fetch_page(
                "http://127.0.0.1:9/",
                &FetchOptions::default(),
                false,
                &bad_proxy,
            ))
            .unwrap_err();
        assert!(error.contains("Invalid web proxy URL"), "{error}");
        assert!(!error.contains(login), "{error}");
    }

    #[test]
    fn chunked_over_cap_aborts_before_full_body() {
        let first_chunk = vec![b'a'; 32];
        let (url, server) = serve_chunked_abort_probe(first_chunk);
        let opts = FetchOptions {
            max_bytes: 16,
            ..FetchOptions::default()
        };
        let error = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap_err();
        let client_closed = server.join().unwrap();
        assert!(error.contains("maxBytes"), "{error}");
        assert!(
            client_closed,
            "client kept reading after the cap error instead of aborting the body"
        );
    }

    #[test]
    fn streaming_aborts_decompressed_bodies_over_cap() {
        assert!(GZIP_BIG.len() <= 1024);
        assert!(BROTLI_SMALL.len() <= 80);
        assert!(FIXTURE_TEXT.len() > 80);
        let (url, server) = serve(2, |index, _| match index {
            0 => compressed_response("gzip", GZIP_BIG),
            _ => compressed_response("br", BROTLI_SMALL),
        });
        let config = test_config(false);
        for (encoding, max_bytes) in [("gzip", 1024), ("br", 80)] {
            let opts = FetchOptions {
                max_bytes,
                ..FetchOptions::default()
            };
            let error = runtime()
                .block_on(fetch_page(&url, &opts, false, &config))
                .unwrap_err();
            assert!(error.contains("maxBytes"), "{encoding}: {error}");
        }
        server.join().unwrap();
    }

    #[test]
    fn streaming_reads_large_body_within_cap() {
        let body = vec![b'L'; 1_000_000];
        let (url, server) = serve(1, move |_, _| chunked_response(&[body.as_slice()]));
        let opts = FetchOptions {
            max_bytes: 2_000_000,
            ..FetchOptions::default()
        };
        let page = runtime()
            .block_on(fetch_page(&url, &opts, false, &test_config(false)))
            .unwrap();
        server.join().unwrap();
        assert_eq!(page.body.len(), 1_000_000);
        assert!(page.body.iter().all(|&byte| byte == b'L'));
    }

    #[test]
    fn writer_streams_chunks_and_aborts_at_cap() {
        let (url, server) = serve(2, |index, _| match index {
            0 => chunked_response(&[&b"abcd"[..], &b"efgh"[..]]),
            _ => chunked_response(&[&b"hello"[..], &b"world"[..]]),
        });
        let config = test_config(false);
        let opts = FetchOptions {
            max_bytes: 6,
            ..FetchOptions::default()
        };
        let mut written = Vec::new();
        let error = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &opts,
                false,
                &config,
                &mut written,
            ))
            .unwrap_err();
        assert!(error.contains("maxBytes"), "{error}");
        assert_eq!(written, b"abcd");
        let mut written = Vec::new();
        let meta = runtime()
            .block_on(fetch_to_writer_page(
                &url,
                &FetchOptions {
                    max_bytes: 10,
                    ..FetchOptions::default()
                },
                false,
                &config,
                &mut written,
            ))
            .unwrap();
        assert_eq!(meta.bytes, 10);
        assert_eq!(written, b"helloworld");
        server.join().unwrap();
    }
}

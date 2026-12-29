//! fetch.rs
//! tools::web::fetch
//!
//! fetch-page-text handler: native HTTPS fetch, bot-challenge fallback sources, dump rendering,
//! PDF text through pdftotext, char-window paging over recently rendered pages, and errors for
//! every response that carries no readable content (non-2xx, challenge, login wall, binary, empty).
//! A nearly empty page that could not be completed carries a note.
//!

use super::pdf::{is_pdf, read_pdf};
use super::{fetch_options, opt_bool, opt_str, opt_u64};
use crate::core::batch::{FETCH_PLAN, create_batch_response, run_batch_parallel};
use crate::core::cancel::{current_cancel_flag, enter_cancel_scope};
use crate::core::response::RawResult;
use crate::core::web::{
    AlternatePage, DEFAULT_TIMEOUT_MS, DumpMode, FetchOptions, FetchWatch, FetchedPage, LOGIN_WALL,
    binary_body, empty_render_reason, enter_redial_scope, fetch_alternate, finish_page, http_fetch,
    is_redial_scope, is_script_shell, parse_dump, render_html, sanitize_detail, thin_page_note,
};
use crate::tools::args::common::char_byte_index;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

// offset 페이징용 렌더 결과 보관 한도
const PAGE_CACHE_TTL: Duration = Duration::from_secs(300);
const PAGE_CACHE_BYTES: usize = 16 * 1024 * 1024;
static PAGE_CACHE: Mutex<VecDeque<CachedPage>> = Mutex::new(VecDeque::new());

// 1. fetch-page-text (TIER-1 native HTTPS) ------------------------------------
// 렌더 결과 페이징 창 (문자 단위)
#[derive(Clone, Copy)]
struct PageWindow {
    offset: u64,
    max_chars: Option<u64>,
    fallback: bool,
}

// 다운로드 옵션과 무관하게 같은 렌더 결과를 가리키는 키
#[derive(Clone, PartialEq, Eq)]
struct PageKey {
    url: String,
    mode: DumpMode,
    user_agent: String,
    fallback: bool,
}
struct RenderedPage {
    text: String,
    final_url: String,
    status: u16,
    content_type: String,
    bytes: usize,
    alternate: Option<AlternateSource>,
    note: Option<String>,
}
struct AlternateSource {
    via: String,
    source_url: String,
    // 순환 이동으로 끝난 원 요청은 상태 없음
    origin_status: Option<u16>,
    origin_blocked_by: Option<&'static str>,
}
struct CachedPage {
    key: PageKey,
    page: Arc<RenderedPage>,
    stored: Instant,
}

pub fn handle_fetch_page_text(args: &Value) -> RawResult {
    let default_dump = opt_str(args, "dump").unwrap_or("markdown").to_string();
    let opts = fetch_options(args, FetchOptions::default().max_bytes);
    let allow_private = false;
    let window = PageWindow {
        offset: opt_u64(args, "offset").unwrap_or(0),
        max_chars: opt_u64(args, "maxChars"),
        fallback: opt_bool(args, "fallback", true),
    };

    let mut items: Vec<Value> = Vec::new();
    if let Some(url) = opt_str(args, "url") {
        items.push(json!({ "url": url }));
    }
    if let Some(list) = args.get("items").and_then(Value::as_array) {
        items.extend(list.iter().cloned());
    }
    if items.is_empty() {
        return RawResult::error("url or items is required");
    }

    let results = run_batch_parallel(&items, FETCH_PLAN, move |item| {
        fetch_one(item, &opts, &default_dump, allow_private, window)
    });
    create_batch_response("fetch-page-text", results, true)
}

fn fetch_one(
    item: &Value,
    base_opts: &FetchOptions,
    default_dump: &str,
    allow_private: bool,
    window: PageWindow,
) -> RawResult {
    let Some(url) = opt_str(item, "url") else {
        return RawResult::error("url must be a string");
    };
    let dump_str = opt_str(item, "dump").unwrap_or(default_dump);
    let mode = match parse_dump(dump_str) {
        Ok(mode) => mode,
        Err(error) => return RawResult::error(error),
    };

    let mut opts = base_opts.clone();
    if let Some(value) = opt_u64(item, "timeoutMs") {
        opts.timeout_ms = value;
    }
    if let Some(value) = opt_u64(item, "maxBytes") {
        opts.max_bytes = value;
    }
    if let Some(value) = opt_str(item, "userAgent") {
        opts.user_agent = value.to_string();
    }
    let _redial = enter_redial_scope(opts.timeout_ms > DEFAULT_TIMEOUT_MS);

    let offset = opt_u64(item, "offset").unwrap_or(window.offset) as usize;
    let max_chars = opt_u64(item, "maxChars")
        .or(window.max_chars)
        .map(|value| value as usize);
    let key = PageKey {
        url: url.to_string(),
        mode,
        user_agent: opts.user_agent.clone(),
        fallback: opt_bool(item, "fallback", window.fallback),
    };
    let cached = (offset > 0).then(|| cached_page(&key)).flatten();
    let page = match cached {
        Some(page) => page,
        None => match load_page(&key, &opts, allow_private) {
            Ok(page) => store_page(key, page),
            Err(error) => return RawResult::error(error),
        },
    };

    let rendered = page.text.as_str();
    let total_chars = rendered.chars().count();
    let start = char_byte_index(rendered, offset);
    let end = max_chars.map_or(rendered.len(), |count| {
        start + char_byte_index(&rendered[start..], count)
    });
    let page_text = &rendered[start..end];
    let returned_chars = page_text.chars().count();
    let mut body = match &page.alternate {
        Some(source) => {
            let gate = source
                .origin_blocked_by
                .map(|label| format!(": {label}"))
                .unwrap_or_default();
            let origin = source
                .origin_status
                .map_or("redirected in a loop".to_string(), |status| {
                    format!("returned HTTP {status}{gate}")
                });
            format!(
                "{} (via {}; origin {origin}):\n{page_text}",
                page.final_url, source.via
            )
        }
        None => format!("{}:\n{}", page.final_url, page_text),
    };
    let next = offset + returned_chars;
    if max_chars.is_some() && next < total_chars {
        body.push_str(&format!(
            "\n[more: next offset={next} of {total_chars} chars]"
        ));
    }
    if offset >= total_chars {
        body.push_str(&format!(
            "[end: offset={offset} is past the last of {total_chars} chars]"
        ));
    }
    if let Some(note) = &page.note {
        body.push_str(&format!("\n{note}"));
    }
    let mut structured = json!({
        "url": url,
        "finalUrl": page.final_url,
        "status": page.status,
        "contentType": page.content_type,
        "bytes": page.bytes,
        "dump": dump_str,
        "totalChars": total_chars
    });
    if offset > 0 {
        structured["offset"] = json!(offset);
    }
    if let Some(note) = &page.note {
        structured["note"] = json!(note);
    }
    if let Some(source) = &page.alternate {
        structured["via"] = json!(source.via);
        structured["sourceUrl"] = json!(source.source_url);
        structured["originStatus"] = json!(source.origin_status);
        if let Some(label) = source.origin_blocked_by {
            structured["originBlockedBy"] = json!(label);
        }
    }
    RawResult::structured(body, structured)
}

// 2. Page loading -------------------------------------------------------------
// 원 응답과 대체 소스가 timeoutMs 하나를 나눠 쓴다.
fn load_page(
    key: &PageKey,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<RenderedPage, String> {
    let started = Instant::now();
    let time_left = || FetchOptions {
        timeout_ms: opts
            .timeout_ms
            .saturating_sub(started.elapsed().as_millis() as u64),
        ..opts.clone()
    };
    let origin = match http_fetch(&key.url, opts, allow_private) {
        Ok(page) => page,
        // 쿠키 점검의 순환 이동은 다른 신원이나 브라우저로 끝날 수 있음
        Err(error) if key.fallback && error.contains("Too many HTTP redirects") => {
            return load_alternate(&key.url, &time_left(), allow_private)
                .and_then(|alternate| render_alternate(alternate, key.mode, None, &time_left()))
                .map_err(|failures| {
                    format!("{error}\nFallback tried:\n- {}", failures.join("\n- "))
                });
        }
        Err(error) => return Err(error),
    };

    // 봇 챌린지·로그인 이동·403/429/503은 대체 소스로 재시도하고,
    // 성공하면 출처 라벨을, 실패하면 소스별 실패 사유를 결과에 싣는다.
    let is_refused = origin.challenge.is_some() || matches!(origin.status, 403 | 429 | 503);
    if key.fallback && is_refused {
        // 읽을 수 없는 대체본은 실패 사유가 되고, 원 응답 오류가 결과로 남는다.
        return load_alternate(&key.url, &time_left(), allow_private)
            .and_then(|alternate| {
                render_alternate(alternate, key.mode, Some(&origin), &time_left())
            })
            .or_else(|failures| render_page(&origin, key.mode, None, &failures, &time_left()));
    }

    // 글이 없는 스크립트 껍데기는 완성본으로, 완성하지 못하면 원 응답에 안내를 붙임
    let is_shell = key.mode != DumpMode::Html && is_script_shell(&origin);
    if key.fallback && is_shell {
        let (shell, limits) = (origin.clone(), time_left());
        let finished = run_watched(&time_left(), move || {
            finish_page(&shell, &limits, allow_private)
        });
        let finished = finished
            .ok()
            .flatten()
            .map(|page| render_alternate(page, key.mode, Some(&origin), &time_left()));
        if let Some(Ok(page)) = finished {
            return Ok(page);
        }
    }
    let mut page = render_page(&origin, key.mode, None, &[], &time_left())?;
    page.note = is_shell.then(|| thin_page_note(&origin, false)).flatten();
    Ok(page)
}
fn render_alternate(
    alternate: AlternatePage,
    mode: DumpMode,
    origin: Option<&FetchedPage>,
    opts: &FetchOptions,
) -> Result<RenderedPage, Vec<String>> {
    let source = AlternateSource {
        via: alternate.via,
        source_url: alternate.source_url,
        origin_status: origin.map(|page| page.status),
        origin_blocked_by: origin.and_then(|page| page.challenge),
    };
    let mut page =
        render_page(&alternate.page, mode, Some(source), &[], opts).map_err(|error| vec![error])?;
    if mode != DumpMode::Html {
        page.note = thin_page_note(&alternate.page, true);
    }
    Ok(page)
}
fn load_alternate(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<AlternatePage, Vec<String>> {
    let (target, limits) = (url.to_string(), opts.clone());
    run_watched(opts, move || {
        fetch_alternate(&target, &limits, allow_private)
    })
    .unwrap_or_else(|error| Err(vec![error]))
}
// 별도 스레드라 그 안의 어떤 블로킹(DNS 포함)도 제한 시간·취소를 넘겨 호출자를 붙잡지 못한다.
pub(super) fn run_watched<T: Send + 'static>(
    opts: &FetchOptions,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    let watch = FetchWatch::start(opts.timeout_ms);
    let (sender, inbox) = mpsc::sync_channel(1);
    let (cancel, is_redial) = (current_cancel_flag(), is_redial_scope());
    thread::Builder::new()
        .name("web-fallback".to_string())
        .spawn(move || {
            let _scope = enter_cancel_scope(cancel);
            let _redial = enter_redial_scope(is_redial);
            let _ = sender.send(work());
        })
        .map_err(|error| format!("Failed to start the fallback thread: {error}"))?;
    watch.receive(&inbox)
}

// 읽을 수 있는 2xx 본문만 결과가 되고, 나머지는 원인·다음 행동을 담은 오류가 된다.
// Non-HTML bodies (JSON, plain text) cannot be extracted, so they pass through as raw text.
// A PDF gives the text of its pages in every dump mode.
fn render_page(
    page: &FetchedPage,
    mode: DumpMode,
    alternate: Option<AlternateSource>,
    fallback_failures: &[String],
    opts: &FetchOptions,
) -> Result<RenderedPage, String> {
    let binary = binary_body(&page.content_type, &page.body);
    let body = match binary {
        Some(_) => String::new(),
        None => page.body_text(),
    };
    let mode = if page.is_html() { mode } else { DumpMode::Html };
    let base = Some(page.final_url.as_str());
    let failed = page.challenge.is_some() || !(200..300).contains(&page.status);
    let rendered = render_html(mode, &body, base);
    if failed {
        let snippet = rendered.unwrap_or_default();
        return Err(http_failure_text(page, &snippet, fallback_failures));
    }
    let origin = format!(
        "HTTP {} from {}",
        page.status,
        sanitize_detail(&page.final_url)
    );
    let save_hint = |kind: &str| {
        format!(
            "{origin} is {kind} ({} bytes, {}), not text; save it with download-url-to-file, then open it with read-whole-files",
            page.body.len(),
            page.content_type
        )
    };
    let text = match binary {
        Some(kind) if is_pdf(&page.body) => read_pdf(&page.body, opts)
            .map_err(|reason| format!("{} (text not read here: {reason})", save_hint(kind)))?,
        Some(kind) => return Err(save_hint(kind)),
        None => rendered?,
    };
    if binary.is_none()
        && let Some(reason) = empty_render_reason(mode, &body, &text, base)
    {
        return Err(format!("{origin} has nothing to read: {reason}"));
    }
    Ok(RenderedPage {
        text,
        final_url: page.final_url.clone(),
        status: page.status,
        content_type: page.content_type.clone(),
        bytes: page.body.len(),
        alternate,
        note: None,
    })
}

// non-2xx 에러 텍스트: 상태코드 + 차단 판정 + 봇차단/인증 힌트 + 대체 소스 시도 + 본문 스니펫.
fn http_failure_text(page: &FetchedPage, rendered: &str, fallback_failures: &[String]) -> String {
    let mut text = format!(
        "HTTP {} from {}",
        page.status,
        sanitize_detail(&page.final_url)
    );
    if let Some(label) = page.challenge {
        text.push_str(&format!("\nBlocked by: {label}."));
    }
    let hint = match (page.status, page.challenge) {
        (_, Some(LOGIN_WALL)) => {
            "\nHint: the site sent this request to its login page, so the requested page was not read; use the site's API or another public URL. To read the login page itself, fetch the address above."
        }
        (_, Some(_)) | (403 | 429 | 503, None) => {
            "\nHint: likely a bot filter or rate limit; fetch the site's official API or raw source URL instead (REST/JSON API, raw.githubusercontent.com, package registry)."
        }
        (401, None) => "\nHint: the resource requires authentication.",
        _ => "",
    };
    text.push_str(hint);
    if !fallback_failures.is_empty() {
        text.push_str("\nFallback tried:");
        for failure in fallback_failures {
            text.push_str(&format!("\n- {failure}"));
        }
    }
    let trimmed = rendered.trim();
    let mut snippet: String = trimmed.chars().take(600).collect();
    if snippet.len() < trimmed.len() {
        snippet.push('…');
    }
    if !snippet.is_empty() {
        text.push_str(&format!("\nBody snippet:\n{snippet}"));
    }
    text
}

// 3. Rendered page cache ------------------------------------------------------
fn cached_page(key: &PageKey) -> Option<Arc<RenderedPage>> {
    let mut cache = PAGE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|entry| entry.stored.elapsed() < PAGE_CACHE_TTL);
    let entry = cache.iter().find(|entry| entry.key == *key)?;
    Some(entry.page.clone())
}
// 오래된 항목부터 밀어내 전체 바이트를 한도 안에 둔다.
fn store_page(key: PageKey, page: RenderedPage) -> Arc<RenderedPage> {
    let page = Arc::new(page);
    if page.text.len() > PAGE_CACHE_BYTES {
        return page;
    }
    let mut cache = PAGE_CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    cache.retain(|entry| entry.key != key && entry.stored.elapsed() < PAGE_CACHE_TTL);
    cache.push_back(CachedPage {
        key,
        page: page.clone(),
        stored: Instant::now(),
    });
    let mut held: usize = cache.iter().map(|entry| entry.page.text.len()).sum();
    while held > PAGE_CACHE_BYTES
        && let Some(evicted) = cache.pop_front()
    {
        held -= evicted.page.text.len();
    }
    page
}

#[cfg(test)]
mod tests {
    use super::super::pdf::two_page_pdf;
    use super::*;
    use crate::core::web::serve_loopback_http;

    #[test]
    fn fallback_thread_keeps_the_redial_scope() {
        let opts = FetchOptions::default();
        for is_redial in [true, false] {
            let _redial = enter_redial_scope(is_redial);
            assert_eq!(run_watched(&opts, is_redial_scope), Ok(is_redial));
        }
    }
    #[test]
    fn web_fetch_blocks_private() {
        // loopback(localhost)은 이제 허용되지만, 메타데이터 등 사설 주소는 SSRF guard가 계속 차단한다.
        let result =
            handle_fetch_page_text(&json!({ "url": "http://169.254.169.254/latest/meta-data/" }));
        assert!(result.is_error);
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("169.254.169.254") || text.to_lowercase().contains("blocked"));
    }

    #[test]
    fn web_fetch_errors_on_http_4xx_with_snippet_and_hint() {
        // 403 본문이 정상 콘텐츠처럼 흐르면 안 되고, 상태·스니펫·봇 차단 힌트가
        // 담긴 에러로 끝나야 한다.
        let (url, server) = serve_loopback_http(0, |_| {
            let body = "<html><body>Access denied by bot filter</body></html>";
            format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let result = handle_fetch_page_text(&json!({ "url": url }));
        server.join().unwrap();
        assert!(result.is_error, "{result:?}");
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("HTTP 403"), "{text}");
        assert!(text.contains("rate limit"), "{text}");
        assert!(text.contains("Access denied"), "{text}");
    }

    #[test]
    fn web_fetch_names_challenge_and_lists_fallback_attempts() {
        // 챌린지 헤더 응답은 벤더 판정과 대체 소스 시도 결과를 한 에러에 담는다
        // (loopback은 대체 소스를 건너뛰므로 네트워크를 쓰지 않는다).
        for (fallback, expect_attempts) in [(true, true), (false, false)] {
            let (url, server) = serve_loopback_http(0, |_| {
                let body = "<html><head><title>Just a moment...</title></head><body>challenge-platform</body></html>";
                format!(
                    "HTTP/1.1 403 Forbidden\r\nServer: cloudflare\r\ncf-mitigated: challenge\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            });
            let result = handle_fetch_page_text(&json!({ "url": url, "fallback": fallback }));
            server.join().unwrap();
            assert!(result.is_error, "{result:?}");
            let text = result.content[0]["text"].as_str().unwrap_or_default();
            assert!(text.contains("HTTP 403"), "{text}");
            assert!(
                text.contains("Blocked by: Cloudflare JS challenge"),
                "{text}"
            );
            assert_eq!(text.contains("Fallback tried:"), expect_attempts, "{text}");
        }
    }

    #[test]
    fn web_fetch_rejects_challenge_page_served_with_200() {
        // 200 상태로 온 챌린지 페이지도 콘텐츠가 아니라 차단 에러로 끝난다
        let (url, server) = serve_loopback_http(0, |_| {
            let body = "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={}</script></body></html>";
            format!(
                "HTTP/1.1 200 OK\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let result = handle_fetch_page_text(&json!({ "url": url }));
        server.join().unwrap();
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("HTTP 200") && text.contains("Blocked by:"),
            "{text}"
        );
    }

    #[test]
    fn web_fetch_pages_rendered_text_with_offset_and_max_chars() {
        let (url, server) = serve_loopback_http(0, |_| {
            let body: String = (0..1_000).map(|index| format!("{:04}\n", index)).collect();
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let result = handle_fetch_page_text(&json!({ "url": url, "offset": 10, "maxChars": 10 }));
        server.join().unwrap();
        assert!(!result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("0002\n0003\n"), "{text}");
        assert!(
            text.contains("[more: next offset=20 of 5000 chars]"),
            "{text}"
        );
    }

    #[test]
    fn web_fetch_reads_a_pdf_and_pages_its_text() {
        let fetch = |body: String, extra: Value| {
            let (url, server) = serve_loopback_http(0, move |_| {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            });
            let mut args = json!({ "url": url });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let result = handle_fetch_page_text(&args);
            server.join().unwrap();
            let text = result.content[0]["text"].as_str().unwrap().to_string();
            (result.is_error, text)
        };

        // 읽을 수 없는 PDF는 저장 안내
        let (failed, text) = fetch("%PDF-1.7 raw".to_string(), json!({}));
        assert!(failed, "{text}");
        assert!(text.contains("save it with download-url-to-file"), "{text}");
        let (failed, text) = fetch(two_page_pdf("", ""), json!({}));
        assert!(failed, "{text}");
        assert!(text.contains("save it with download-url-to-file"), "{text}");

        // pdftotext 미설치 시 생략
        if text.contains("pdftotext not found") {
            eprintln!("skip web_fetch_reads_a_pdf_and_pages_its_text: {text}");
            return;
        }
        let (failed, text) = fetch(two_page_pdf("Alpha", "Beta"), json!({}));
        assert!(!failed, "{text}");
        assert!(text.contains("--- page 1 ---\nAlpha"), "{text}");
        assert!(text.contains("--- page 2 ---\nBeta"), "{text}");
        let window = json!({ "offset": 4, "maxChars": 6 });
        let (failed, text) = fetch(two_page_pdf("Alpha", "Beta"), window);
        assert!(!failed, "{text}");
        assert!(text.contains("page 1\n[more: next offset=10 of "), "{text}");
    }

    #[test]
    fn web_fetch_accepts_max_timeout_ms() {
        let (url, server) = serve_loopback_http(0, |_| {
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello"
                .to_string()
        });
        let result = handle_fetch_page_text(&json!({ "url": url, "timeoutMs": u64::MAX }));
        server.join().unwrap();
        assert!(!result.is_error, "{result:?}");
    }

    #[test]
    fn web_fetch_survives_deep_nesting() {
        let (url, server) = serve_loopback_http(0, |_| {
            let body = format!("{}deep", "<div>".repeat(100_000));
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let result = handle_fetch_page_text(&json!({ "url": url, "dump": "markdown" }));
        server.join().unwrap();
        assert!(!result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.ends_with("deep"), "{text}");
    }

    #[test]
    fn web_extract_survives_deep_nesting() {
        // 덤프 모드별 항목 (풀 스레드)
        let html = format!(
            "<p><a href=\"/x\">deep</a></p>{}tail",
            "<div>".repeat(100_000)
        );
        let dumps = ["html", "text", "markdown", "links", "readability"];
        let items: Vec<Value> = dumps
            .iter()
            .map(|dump| json!({ "html": html, "dump": dump, "baseUrl": "https://ex.com/" }))
            .collect();
        let result = crate::tools::web::handle_convert_html_to_text(&json!({ "items": items }));
        assert!(!result.is_error, "{result:?}");
        let outcomes = &result.structured.as_ref().unwrap()["results"];
        for (index, dump) in dumps.iter().enumerate() {
            assert_eq!(outcomes[index]["ok"], true, "{dump}");
        }
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("[deep](https://ex.com/x)\n\ntail"),
            "markdown"
        );
        assert!(text.contains("https://ex.com/x"), "links");
    }
}

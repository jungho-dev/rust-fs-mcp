//! search.rs
//! tools::web::search
//!
//! search-web handler: query, queries[], or items[] through core::web::web_search (Auto asks
//! the engines in turn), compact numbered hits, and optional fetchTop page text of the top hits so
//! one call can replace a search plus several fetch-page-text rounds.
//!

use super::pdf::{is_pdf, read_pdf};
use super::{opt_str, opt_u64};
use crate::core::batch::{FETCH_PLAN, create_batch_response, run_batch_parallel};
use crate::core::cancel::{current_cancel_flag, enter_cancel_scope};
use crate::core::response::RawResult;
use crate::core::web::{
    DumpMode, FetchOptions, SearchEngine, SearchHit, SearchOutcome, binary_body,
    empty_render_reason, enter_redial_scope, http_fetch, is_redial_scope, parse_engine,
    render_html, thin_page_note, web_search,
};
use serde_json::{Value, json};
use std::thread;
use std::time::Instant;

const DEFAULT_MAX_RESULTS: u64 = 10;
const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 15_000;
const DEFAULT_PAGE_TIMEOUT_MS: u64 = 10_000;
const DEFAULT_FETCH_CHARS: u64 = 3_000;
const MAX_FETCH_TOP: u64 = 5;
// 페이지 본문 수집 상한 (렌더 전 원문)
const PAGE_MAX_BYTES: u64 = 5_000_000;

// 호출 기본값 (항목별 덮어쓰기 가능)
#[derive(Clone)]
struct SearchDefaults {
    max_results: u64,
    engine: String,
    lang: Option<String>,
    fetch_top: u64,
    fetch_chars: u64,
    timeout_ms: u64,
}

// 1. search-web ---------------------------------------------------------------
pub fn handle_search_web(args: &Value) -> RawResult {
    // 1) query / queries[] / items[] 를 항목 목록으로
    let mut items: Vec<Value> = Vec::new();
    if let Some(query) = opt_str(args, "query") {
        items.push(json!({ "query": query }));
    }
    if let Some(list) = args.get("queries").and_then(Value::as_array) {
        items.extend(
            list.iter()
                .filter_map(Value::as_str)
                .map(|query| json!({ "query": query })),
        );
    }
    if let Some(list) = args.get("items").and_then(Value::as_array) {
        items.extend(list.iter().cloned());
    }
    if items.is_empty() {
        return RawResult::error("query, queries, or items is required");
    }

    // 2) 기본값, 단일 항목은 배치 봉투 없이 바로 반환
    let defaults = SearchDefaults {
        max_results: opt_u64(args, "maxResults").unwrap_or(DEFAULT_MAX_RESULTS),
        engine: opt_str(args, "engine").unwrap_or("auto").to_string(),
        lang: opt_str(args, "lang").map(str::to_string),
        fetch_top: opt_u64(args, "fetchTop").unwrap_or(0),
        fetch_chars: opt_u64(args, "fetchChars").unwrap_or(DEFAULT_FETCH_CHARS),
        timeout_ms: opt_u64(args, "timeoutMs").unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS),
    };
    if items.len() == 1 {
        return search_one(&items[0], &defaults);
    }
    let results = run_batch_parallel(&items, FETCH_PLAN, move |item| search_one(item, &defaults));
    create_batch_response("search-web", results, true)
}

fn search_one(item: &Value, defaults: &SearchDefaults) -> RawResult {
    // 1) 항목 인자
    let Some(query) = opt_str(item, "query")
        .map(str::trim)
        .filter(|query| !query.is_empty())
    else {
        return RawResult::error("query must be a non-empty string");
    };
    let engine_name = opt_str(item, "engine").unwrap_or(&defaults.engine);
    let engine = match parse_engine(engine_name) {
        Ok(engine) => engine,
        Err(error) => return RawResult::error(error),
    };
    let max_results = opt_u64(item, "maxResults").unwrap_or(defaults.max_results) as usize;
    let lang = opt_str(item, "lang")
        .or(defaults.lang.as_deref())
        .unwrap_or_else(|| {
            let korean = query
                .chars()
                .any(|ch| ('\u{ac00}'..='\u{d7a3}').contains(&ch));
            if korean { "ko" } else { "en" }
        });
    let fetch_top = opt_u64(item, "fetchTop")
        .unwrap_or(defaults.fetch_top)
        .min(MAX_FETCH_TOP) as usize;
    let fetch_chars = opt_u64(item, "fetchChars").unwrap_or(defaults.fetch_chars) as usize;
    let timeout_ms = opt_u64(item, "timeoutMs").unwrap_or(defaults.timeout_ms);
    let opts = FetchOptions {
        timeout_ms,
        ..FetchOptions::default()
    };
    let _redial = enter_redial_scope(timeout_ms > DEFAULT_SEARCH_TIMEOUT_MS);

    // 2) 검색
    let outcome = match web_search(query, max_results, lang, engine, &opts) {
        Ok(outcome) => outcome,
        Err(failure) => {
            return RawResult::error(format!(
                "search-web failed for \"{query}\":\n- {}\n{}",
                failure.failures.join("\n- "),
                describe_hint(engine, &failure.unreachable)
            ));
        }
    };

    // 3) 본문: 번호 목록 + 상위 페이지 본문
    let mut body = render_hits(query, &outcome);
    let pages = fetch_pages(
        &outcome.hits[..fetch_top.min(outcome.hits.len())],
        fetch_chars,
    );
    for (index, (hit, page)) in outcome.hits.iter().zip(&pages).enumerate() {
        body.push_str(&format!("\n\n[{}] {}\n{page}", index + 1, hit.url));
    }
    let mut structured = json!({
        "query": query,
        "engine": outcome.engine,
        "count": outcome.hits.len(),
    });
    if !pages.is_empty() {
        structured["fetched"] = json!(pages.len());
    }
    if !outcome.failures.is_empty() {
        structured["fallbackFrom"] = json!(outcome.failures);
    }
    RawResult::structured(body, structured)
}

// 바꿀 엔진이 없는 실패는 엔진 변경을 권하지 않음
fn describe_hint(engine: SearchEngine, unreachable: &[&str]) -> String {
    // 1. 연결하지 못한 다른 엔진
    if !unreachable.is_empty() {
        return format!(
            "Hint: other engines could not be reached from this network just now ({}); retry later or use fetch-page-text on a known URL.",
            unreachable.join(", ")
        );
    }

    // 2. 모두 물은 auto 와 Google 은 바꿀 곳 없음
    if matches!(engine, SearchEngine::Auto | SearchEngine::Google) {
        return "Hint: retry later or use fetch-page-text on a known URL.".to_string();
    }
    "Hint: retry later, switch engine, or use fetch-page-text on a known URL.".to_string()
}

fn render_hits(query: &str, outcome: &SearchOutcome) -> String {
    let mut text = format!("{} results for \"{query}\"", outcome.engine);
    let notes = outcome.failures.join("; ");
    if outcome.hits.is_empty() {
        text.push_str(": none");
        if !notes.is_empty() {
            text.push_str(&format!(" (other engines; {notes})"));
        }
        return text;
    }
    if !notes.is_empty() {
        text.push_str(&format!(" (fallback; {notes})"));
    }
    text.push(':');
    for (index, hit) in outcome.hits.iter().enumerate() {
        text.push_str(&format!("\n{}. {}\n   {}", index + 1, hit.title, hit.url));
        if !hit.snippet.is_empty() {
            text.push_str(&format!("\n   {}", hit.snippet));
        }
    }
    text
}

// 상위 결과 페이지를 병렬로 받아 readability 텍스트 앞부분만 남긴다.
// 실패·차단은 한 줄 사유로 대신해 검색 결과 자체는 살린다.
fn fetch_pages(hits: &[SearchHit], fetch_chars: usize) -> Vec<String> {
    let opts = FetchOptions {
        timeout_ms: DEFAULT_PAGE_TIMEOUT_MS,
        max_bytes: PAGE_MAX_BYTES,
        ..FetchOptions::default()
    };
    thread::scope(|scope| {
        let handles: Vec<_> = hits
            .iter()
            .map(|hit| {
                let (opts, cancel) = (&opts, current_cancel_flag());
                let is_redial = is_redial_scope();
                scope.spawn(move || {
                    let _scope = enter_cancel_scope(cancel);
                    let _redial = enter_redial_scope(is_redial);
                    let text = match page_text(&hit.url, opts) {
                        Ok(text) => text,
                        Err(reason) => return format!("(fetch failed: {reason})"),
                    };
                    let trimmed = text.trim();
                    let mut kept: String = trimmed.chars().take(fetch_chars).collect();
                    if kept.len() < trimmed.len() {
                        kept.push_str("… [cut; fetch-page-text the URL for more]");
                    }
                    kept
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| "(fetch failed: worker panicked)".to_string())
            })
            .collect()
    })
}

// fetch-page-text와 같은 기준: 읽을 수 있는 2xx 본문만 텍스트
fn page_text(url: &str, opts: &FetchOptions) -> Result<String, String> {
    let started = Instant::now();
    let page = http_fetch(url, opts, false)?;
    let status = page.status;
    if let Some(label) = page.challenge {
        return Err(format!("HTTP {status} {label}"));
    }
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}"));
    }
    if is_pdf(&page.body) {
        let elapsed = started.elapsed().as_millis() as u64;
        let limits = FetchOptions {
            timeout_ms: opts.timeout_ms.saturating_sub(elapsed),
            ..opts.clone()
        };
        if let Ok(text) = read_pdf(&page.body, &limits) {
            return Ok(text);
        }
    }
    if let Some(kind) = binary_body(&page.content_type, &page.body) {
        return Err(format!("{kind}; use download-url-to-file"));
    }
    let body = page.body_text();
    let mode = if page.is_html() {
        DumpMode::Readability
    } else {
        DumpMode::Html
    };
    let base = Some(page.final_url.as_str());
    let text = render_html(mode, &body, base)?;
    match empty_render_reason(mode, &body, &text, base) {
        Some(reason) => Err(format!("nothing to read: {reason}")),
        // 잘려도 남도록 안내가 먼저
        None => Ok(match thin_page_note(&page, false) {
            Some(note) => format!("{note}\n{text}"),
            None => text,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::{MAX_SEARCH_RESULTS, remember_drop};
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    // 요청마다 다음 응답을 주는 로컬 서버
    fn serve(replies: Vec<(&'static str, &'static str, &'static str)>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for (status, content_type, body) in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buffer = [0u8; 8192];
                let _ = stream.read(&mut buffer);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let _ = stream.read(&mut buffer);
            }
        });
        base
    }
    fn hit(url: String) -> SearchHit {
        SearchHit {
            title: "T".to_string(),
            url,
            snippet: String::new(),
        }
    }

    #[test]
    fn requires_a_query() {
        assert!(handle_search_web(&json!({})).is_error);
        assert!(handle_search_web(&json!({ "query": "  " })).is_error);
        let result = handle_search_web(&json!({ "query": "x", "engine": "altavista" }));
        assert!(result.is_error);
    }

    // 1. 실패 안내 ---------------------------------------------------------------
    #[test]
    fn failure_hint_names_only_the_useful_steps() {
        assert_eq!(
            describe_hint(SearchEngine::Google, &[]),
            "Hint: retry later or use fetch-page-text on a known URL."
        );
        assert_eq!(
            describe_hint(SearchEngine::Yandex, &[]),
            "Hint: retry later, switch engine, or use fetch-page-text on a known URL."
        );
        assert_eq!(
            describe_hint(SearchEngine::Google, &["DuckDuckGo", "Yandex"]),
            "Hint: other engines could not be reached from this network just now (DuckDuckGo, Yandex); retry later or use fetch-page-text on a known URL."
        );
    }

    #[test]
    fn renders_numbered_hits_with_fallback_note() {
        let outcome = SearchOutcome {
            engine: "DuckDuckGo",
            hits: vec![SearchHit {
                title: "T".to_string(),
                url: "https://ex.com/".to_string(),
                snippet: "S".to_string(),
            }],
            failures: vec!["Google: HTTP 403".to_string()],
        };
        assert_eq!(
            render_hits("q", &outcome),
            "DuckDuckGo results for \"q\" (fallback; Google: HTTP 403):\n1. T\n   https://ex.com/\n   S"
        );
        assert!(MAX_SEARCH_RESULTS >= DEFAULT_MAX_RESULTS as usize);
    }

    #[test]
    fn fetch_pages_reports_failures_inline() {
        let hits = vec![SearchHit {
            title: "meta".to_string(),
            url: "http://169.254.169.254/".to_string(),
            snippet: String::new(),
        }];
        let pages = fetch_pages(&hits, 100);
        assert!(pages[0].starts_with("(fetch failed:"), "{pages:?}");
    }

    #[test]
    fn empty_results_name_the_engines_that_did_not_answer() {
        let mut outcome = SearchOutcome {
            engine: "Yandex",
            hits: Vec::new(),
            failures: vec!["Google: HTTP 403".to_string()],
        };
        assert_eq!(
            render_hits("q", &outcome),
            "Yandex results for \"q\": none (other engines; Google: HTTP 403)"
        );
        outcome.failures.clear();
        assert_eq!(render_hits("q", &outcome), "Yandex results for \"q\": none");
    }

    #[test]
    fn fetch_pages_keeps_only_readable_text() {
        for (reply, expected) in [
            (("200 OK", "text/plain", "hello text"), "hello text"),
            (
                ("304 Not Modified", "text/html", ""),
                "(fetch failed: HTTP 304)",
            ),
            (
                ("404 Not Found", "text/html", "<p>gone</p>"),
                "(fetch failed: HTTP 404)",
            ),
            (
                ("200 OK", "application/pdf", "%PDF-1.7 raw"),
                "(fetch failed: a PDF document; use download-url-to-file)",
            ),
            (
                ("200 OK", "text/html", ""),
                "(fetch failed: nothing to read: the body is empty)",
            ),
            (
                (
                    "200 OK",
                    "text/html",
                    "<html><body><script>x()</script></body></html>",
                ),
                "(fetch failed: nothing to read: the page has no readable text without running its scripts; dump html shows the source)",
            ),
        ] {
            let pages = fetch_pages(&[hit(serve(vec![reply]))], 100);
            assert_eq!(pages, [expected]);
        }
    }

    #[test]
    fn fetch_pages_names_login_pages_and_empty_shells() {
        let login = vec![
            ("302 Found", "text/html\r\nLocation: /login", ""),
            ("200 OK", "text/html", "<p>Skip</p>"),
        ];
        let shell = vec![(
            "200 OK",
            "text/html",
            "<p>Please enable JavaScript.</p><script src=a.js></script>",
        )];
        let short = vec![("200 OK", "text/html", "<p>pong</p>")];
        let hits = [login, shell, short].map(|replies| hit(serve(replies)));
        let pages = fetch_pages(&hits, 300);
        assert!(
            pages[0].starts_with("(fetch failed: HTTP 200 login page"),
            "{pages:?}"
        );
        assert!(
            pages[1].starts_with("[note: nearly no text (25 chars)"),
            "{pages:?}"
        );
        assert_eq!(pages[2], "pong");
    }

    #[test]
    fn page_threads_keep_the_redial_scope() {
        // 답이 오지 않는 측정용 대역 (RFC 2544)
        let silent = SocketAddr::from(([198, 18, 0, 4], 80));
        remember_drop(silent);
        for (is_redial, expected) in [(false, "not tried again"), (true, " after 2.5 s; ")] {
            let _redial = enter_redial_scope(is_redial);
            let pages = fetch_pages(&[hit(format!("http://{silent}/"))], 100);
            assert!(pages[0].contains(expected), "{pages:?}");
        }
    }
    #[test]
    fn cancel_reaches_the_page_threads() {
        // 접속만 받고 답하지 않는 서버
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let _scope = enter_cancel_scope(Some(Arc::new(AtomicBool::new(true))));
        let started = Instant::now();
        let pages = fetch_pages(&[hit(url)], 100);
        assert!(started.elapsed() < Duration::from_secs(3), "{pages:?}");
        assert!(
            pages[0].to_ascii_lowercase().contains("cancel"),
            "{pages:?}"
        );
    }
}

//! search.rs
//! tools::web::search
//!
//! web-search handler: query, queries[], or items[] through core::web::web_search (Bing first,
//! DuckDuckGo fallback in auto mode; Google on demand), compact numbered hits, page on Bing, and
//! optional fetchTop page text of the top hits so one call can replace a search plus several
//! web-fetch rounds.
//!

use super::{opt_str, opt_u64};
use crate::core::batch::{FETCH_PLAN, create_batch_response, run_batch_parallel};
use crate::core::response::RawResult;
use crate::core::web::{
    DumpMode, FetchOptions, MAX_SEARCH_PAGES, SearchHit, SearchOutcome, http_fetch, parse_engine,
    render_html, web_search,
};
use serde_json::{Value, json};
use std::thread;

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
    page: u64,
    lang: Option<String>,
    fetch_top: u64,
    fetch_chars: u64,
    timeout_ms: u64,
}

// 1. web-search ---------------------------------------------------------------
pub fn handle_web_search(args: &Value) -> RawResult {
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
        page: opt_u64(args, "page")
            .unwrap_or(1)
            .clamp(1, MAX_SEARCH_PAGES as u64),
        lang: opt_str(args, "lang").map(str::to_string),
        fetch_top: opt_u64(args, "fetchTop").unwrap_or(0),
        fetch_chars: opt_u64(args, "fetchChars").unwrap_or(DEFAULT_FETCH_CHARS),
        timeout_ms: opt_u64(args, "timeoutMs").unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS),
    };
    if items.len() == 1 {
        return search_one(&items[0], &defaults);
    }
    let results = run_batch_parallel(&items, FETCH_PLAN, move |item| search_one(item, &defaults));
    create_batch_response("web-search", results, true)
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
    let page = opt_u64(item, "page")
        .unwrap_or(defaults.page)
        .clamp(1, MAX_SEARCH_PAGES as u64) as usize;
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
    let opts = FetchOptions {
        timeout_ms: opt_u64(item, "timeoutMs").unwrap_or(defaults.timeout_ms),
        ..FetchOptions::default()
    };

    // 2) 검색
    let outcome = match web_search(query, max_results, lang, engine, page, &opts) {
        Ok(outcome) => outcome,
        Err(failures) => {
            return RawResult::error(format!(
                "web-search failed for \"{query}\":\n- {}\nHint: retry later, switch engine, or use web-fetch on a known URL.",
                failures.join("\n- ")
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

fn render_hits(query: &str, outcome: &SearchOutcome) -> String {
    let mut text = format!("{} results for \"{query}\"", outcome.engine);
    if !outcome.failures.is_empty() {
        text.push_str(&format!(" (fallback; {})", outcome.failures.join("; ")));
    }
    if outcome.hits.is_empty() {
        text.push_str(": none");
        return text;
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
                let opts = &opts;
                scope.spawn(move || {
                    let page = match http_fetch(&hit.url, opts, false) {
                        Ok(page) => page,
                        Err(error) => return format!("(fetch failed: {error})"),
                    };
                    if page.status >= 400 || page.challenge.is_some() {
                        let label = page.challenge.unwrap_or("blocked");
                        return format!("(fetch failed: HTTP {} {label})", page.status);
                    }
                    let text = if page.is_html() {
                        render_html(
                            DumpMode::Readability,
                            &page.body_text(),
                            Some(&page.final_url),
                        )
                        .unwrap_or_default()
                    } else {
                        page.body_text()
                    };
                    let trimmed = text.trim();
                    let mut kept: String = trimmed.chars().take(fetch_chars).collect();
                    if kept.len() < trimmed.len() {
                        kept.push_str("… [cut; web-fetch the URL for more]");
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::MAX_SEARCH_RESULTS;

    #[test]
    fn requires_a_query() {
        assert!(handle_web_search(&json!({})).is_error);
        assert!(handle_web_search(&json!({ "query": "  " })).is_error);
        let result = handle_web_search(&json!({ "query": "x", "engine": "yandex" }));
        assert!(result.is_error);
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("Unknown engine 'yandex'"), "{text}");
        assert!(
            text.contains("use auto|bing|ddg|duckduckgo|google"),
            "{text}"
        );
    }

    #[test]
    fn rejects_page_beyond_one_outside_bing() {
        for engine in [
            None,
            Some("auto"),
            Some("ddg"),
            Some("google"),
            Some("duckduckgo"),
        ] {
            let mut args = json!({ "query": "x", "page": 2 });
            if let Some(name) = engine {
                args["engine"] = json!(name);
            }
            let result = handle_web_search(&args);
            assert!(result.is_error, "{engine:?}");
            let text = result.content[0]["text"].as_str().unwrap_or_default();
            assert!(
                text.contains("page 2 is supported only with engine bing"),
                "{engine:?}: {text}"
            );
        }
        let clamped =
            handle_web_search(&json!({ "query": "x", "engine": "duckduckgo", "page": 99 }));
        assert!(clamped.is_error);
        let text = clamped.content[0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("page 10 is supported only with engine bing"),
            "{text}"
        );
        let item = handle_web_search(
            &json!({ "items": [{ "query": "x", "engine": "google", "page": 3 }] }),
        );
        assert!(item.is_error);
        let custom = handle_web_search(&json!({ "query": "x", "page": "2", "engine": "google" }));
        assert!(custom.is_error);
        let custom_text = custom.content[0]["text"].as_str().unwrap_or_default();
        assert!(
            custom_text.contains("page 2 is supported only with engine bing"),
            "{custom_text}"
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
}

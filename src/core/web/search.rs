//! search.rs
//! core::web::search
//!
//! Search-engine backends for web-search: Bing HTML first, DuckDuckGo HTML fallback in auto mode,
//! and Google Programmable Search (the cse.google.com element endpoint) when explicitly chosen.
//! Each engine returns plain hits; the tool layer renders them. CSE tokens are cached per engine
//! id and refreshed once when Google rejects one. Every request of one search shares one deadline.
//!

use super::fallback::percent_encode;
use super::http::{FetchOptions, FetchedPage, http_fetch, http_post_form};
use crate::core::html::html_to_text;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

mod bing;

// 웹 전체 검색 공개 CSE 엔진 id (앞에서부터 시도)
const GOOGLE_CSE_IDS: [&str; 3] = [
    "partner-pub-8993703457585266:4862972284",
    "partner-pub-5956360965567042:9380749580",
    "partner-pub-7364574998956639:7193898547",
];
const CSE_TOKEN_TTL: Duration = Duration::from_secs(600);
// CSE·Bing 한 요청 결과 상한
pub const MAX_SEARCH_RESULTS: usize = 20;
// 결과 페이지 상한 (Bing 전용)
pub const MAX_SEARCH_PAGES: usize = 10;
const DUCKDUCKGO_URL: &str = "https://html.duckduckgo.com/html/";

static CSE_TOKENS: OnceLock<Mutex<HashMap<&'static str, CseToken>>> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchEngine {
    Auto,
    Bing,
    Google,
    DuckDuckGo,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
}
#[derive(Clone, Debug)]
pub struct SearchOutcome {
    pub engine: &'static str,
    pub hits: Vec<SearchHit>,
    // 앞선 엔진 실패 사유 (Auto 폴백)
    pub failures: Vec<String>,
}
#[derive(Clone)]
struct CseToken {
    token: String,
    lib_version: String,
    fetched: Instant,
}

// 1. Search entry -------------------------------------------------------------
pub fn parse_engine(value: &str) -> Result<SearchEngine, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(SearchEngine::Auto),
        "bing" => Ok(SearchEngine::Bing),
        "google" => Ok(SearchEngine::Google),
        "duckduckgo" | "ddg" => Ok(SearchEngine::DuckDuckGo),
        other => Err(format!(
            "Unknown engine '{other}' (use auto|bing|ddg|duckduckgo|google)"
        )),
    }
}
// Auto: Bing, then DuckDuckGo when Bing fails or finds nothing. Google runs only when chosen.
fn engine_order(engine: SearchEngine) -> &'static [SearchEngine] {
    match engine {
        SearchEngine::Auto => &[SearchEngine::Bing, SearchEngine::DuckDuckGo],
        SearchEngine::Bing => &[SearchEngine::Bing],
        SearchEngine::Google => &[SearchEngine::Google],
        SearchEngine::DuckDuckGo => &[SearchEngine::DuckDuckGo],
    }
}
// page > 1 is Bing-only; every engine request of one search shares one deadline.
pub fn web_search(
    query: &str,
    count: usize,
    lang: &str,
    engine: SearchEngine,
    page: usize,
    opts: &FetchOptions,
) -> Result<SearchOutcome, Vec<String>> {
    let count = count.clamp(1, MAX_SEARCH_RESULTS);
    let page = page.clamp(1, MAX_SEARCH_PAGES);
    if page > 1 && engine != SearchEngine::Bing {
        return Err(vec![format!(
            "page {page} is supported only with engine bing"
        )]);
    }
    let deadline = Instant::now().checked_add(Duration::from_millis(opts.timeout_ms));
    let mut failures = Vec::new();
    for candidate in engine_order(engine) {
        let (label, attempt) = match candidate {
            SearchEngine::Bing => (
                "Bing",
                bing::search_bing(query, count, lang, page, opts, deadline),
            ),
            SearchEngine::Google => ("Google", search_google(query, count, lang, opts, deadline)),
            SearchEngine::DuckDuckGo => (
                "DuckDuckGo",
                search_duckduckgo(query, count, lang, opts, deadline),
            ),
            SearchEngine::Auto => unreachable!("engine_order yields concrete engines only"),
        };
        match attempt {
            Ok(hits)
                if !hits.is_empty()
                    || *candidate == engine
                    || *candidate == SearchEngine::DuckDuckGo =>
            {
                return Ok(SearchOutcome {
                    engine: label,
                    hits,
                    failures,
                });
            }
            Ok(_) => failures.push(format!("{label}: no results")),
            Err(error) => failures.push(format!("{label}: {error}")),
        }
    }
    Err(failures)
}

// 2. Google Programmable Search (CSE element endpoint) ------------------------
// 토큰 거부·만료는 새 토큰으로 1회 재시도, 그래도 실패하면 다음 엔진 id.
// 연결 자체가 막히면 다른 id도 같은 호스트라 바로 끝낸다.
fn search_google(
    query: &str,
    count: usize,
    lang: &str,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<Vec<SearchHit>, String> {
    let mut last_error = String::new();
    for cx in GOOGLE_CSE_IDS {
        for refresh in [false, true] {
            let attempt = cse_token(cx, refresh, opts, deadline)
                .and_then(|token| cse_query(cx, &token, query, count, lang, opts, deadline));
            let error = match attempt {
                Ok(hits) => return Ok(hits),
                Err(error) => error,
            };
            if error.contains("could not establish a connection") || error.contains("budget") {
                return Err(error);
            }
            last_error = error;
        }
    }
    Err(last_error)
}
fn cse_token(
    cx: &'static str,
    refresh: bool,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<CseToken, String> {
    // 1) 캐시 적중
    let cache = CSE_TOKENS.get_or_init(|| Mutex::new(HashMap::new()));
    if !refresh
        && let Some(cached) = cache.lock().unwrap().get(cx)
        && cached.fetched.elapsed() < CSE_TOKEN_TTL
    {
        return Ok(cached.clone());
    }

    // 2) cse.js에서 토큰·라이브러리 버전 추출
    let url = format!("https://cse.google.com/cse.js?cx={}", percent_encode(cx));
    let page = fetch_within(&url, opts, deadline)?;
    if page.status >= 400 {
        return Err(format!("cse.js returned HTTP {}", page.status));
    }
    let script = page.body_text();
    let quoted_value = |key: &str| {
        let start = script.find(&format!("\"{key}\""))?;
        let rest = &script[start + key.len() + 2..];
        let open = rest.find('"')? + 1;
        let close = rest[open..].find('"')?;
        Some(rest[open..open + close].to_string())
    };
    let token = quoted_value("cse_token").ok_or("cse.js carried no cse_token")?;
    let fresh = CseToken {
        token,
        lib_version: quoted_value("cselibVersion").unwrap_or_default(),
        fetched: Instant::now(),
    };
    cache.lock().unwrap().insert(cx, fresh.clone());
    Ok(fresh)
}
fn cse_query(
    cx: &str,
    token: &CseToken,
    query: &str,
    count: usize,
    lang: &str,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<Vec<SearchHit>, String> {
    // 1) JSONP 요청 (exp·rurl·callback은 빈 값이라도 있어야 403을 피한다)
    let url = cse_element_url(cx, token, query, count, lang);
    let page = fetch_within(&url, opts, deadline)?;
    if page.status >= 400 {
        return Err(format!("element search returned HTTP {}", page.status));
    }

    // 2) JSONP 껍질 제거 후 파싱
    let body = page.body_text();
    let json_text = body
        .find('(')
        .zip(body.rfind(')'))
        .filter(|(open, close)| open < close)
        .map(|(open, close)| &body[open + 1..close])
        .ok_or("element search returned no JSONP payload")?;
    let payload: Value = serde_json::from_str(json_text)
        .map_err(|error| format!("element search returned invalid JSON: {error}"))?;
    if let Some(error) = payload.get("error") {
        return Err(format!("element search error: {error}"));
    }
    let results = payload["results"].as_array().map_or(&[][..], Vec::as_slice);
    let hits = results
        .iter()
        .filter_map(|result| {
            let url = result["unescapedUrl"]
                .as_str()
                .or_else(|| result["url"].as_str())?;
            Some(SearchHit {
                title: result["titleNoFormatting"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                url: url.to_string(),
                snippet: result["contentNoFormatting"]
                    .as_str()
                    .unwrap_or_default()
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" "),
            })
        })
        .take(count)
        .collect();
    Ok(hits)
}
// Google CSE element 요청 URL
fn cse_element_url(cx: &str, token: &CseToken, query: &str, count: usize, lang: &str) -> String {
    format!(
        "https://cse.google.com/cse/element/v1?rsz=filtered_cse&num={count}&hl={}&source=gcsc&cselibv={}&cx={}&q={}&safe=off&cse_tok={}&exp=&callback=google.search.cse.api1&rurl=",
        percent_encode(lang),
        percent_encode(&token.lib_version),
        percent_encode(cx),
        percent_encode(query),
        percent_encode(&token.token)
    )
}

// 3. DuckDuckGo HTML ----------------------------------------------------------
// GET은 연속 호출 시 봇 챌린지(anomaly)로 가기 쉬워 폼 POST를 쓴다.
fn search_duckduckgo(
    query: &str,
    count: usize,
    lang: &str,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<Vec<SearchHit>, String> {
    let region = if lang.eq_ignore_ascii_case("ko") {
        "kr-kr"
    } else {
        ""
    };
    let form = format!("q={}&b=&kl={region}", percent_encode(query));
    let budgeted = budget_options(opts, deadline)?;
    let page = http_post_form(
        DUCKDUCKGO_URL,
        &form,
        "https://html.duckduckgo.com/",
        &budgeted,
        false,
    )?;
    let html = page.body_text();
    if page.status >= 400 || html.contains("anomaly.js") || html.contains("challenge-form") {
        return Err(format!(
            "HTTP {} with a bot challenge (anomaly page)",
            page.status
        ));
    }
    Ok(parse_duckduckgo(&html, count))
}
// result__a 링크·result__snippet 쌍. 광고(y.js) 제외, GET 형식 uddg 리다이렉트 해제.
fn parse_duckduckgo(html: &str, count: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let blocks: Vec<&str> = html.split("class=\"result__a\"").skip(1).collect();
    for block in blocks {
        let Some(href) = attribute_value(block, "href=\"") else {
            continue;
        };
        let url = match href.split_once("uddg=") {
            Some((_, encoded)) => percent_decode(encoded.split('&').next().unwrap_or(encoded)),
            None => decode_entities(href),
        };
        if url.contains("duckduckgo.com/y.js") || !url.starts_with("http") {
            continue;
        }
        let title = block
            .split_once('>')
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or(String::new(), |(inner, _)| html_to_text(inner));
        let snippet = block
            .split_once("class=\"result__snippet\"")
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or(String::new(), |(inner, _)| html_to_text(inner));
        hits.push(SearchHit {
            title: title.split_whitespace().collect::<Vec<_>>().join(" "),
            url,
            snippet: snippet.split_whitespace().collect::<Vec<_>>().join(" "),
        });
        if hits.len() >= count {
            break;
        }
    }
    hits
}

// 4. Shared helpers -----------------------------------------------------------
fn fetch_within(
    url: &str,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<FetchedPage, String> {
    let budgeted = budget_options(opts, deadline)?;
    http_fetch(url, &budgeted, false)
}
// 공용 deadline의 남은 예산을 요청 timeout으로
fn budget_options(opts: &FetchOptions, deadline: Option<Instant>) -> Result<FetchOptions, String> {
    let Some(deadline) = deadline else {
        return Ok(opts.clone());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(format!(
            "search time budget of {}ms exhausted",
            opts.timeout_ms
        ));
    }
    Ok(FetchOptions {
        timeout_ms: (remaining.as_millis() as u64).max(1),
        ..opts.clone()
    })
}
fn attribute_value<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let start = text.find(marker)? + marker.len();
    let end = text[start..].find('"')?;
    Some(&text[start..start + end])
}
fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&#x27;", "'")
        .replace("&quot;", "\"")
}
// %XX와 + 디코딩 (잘못된 시퀀스는 원문 유지)
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(value)) => {
                decoded.push(value);
                index += 3;
            }
            (b'+', _) => {
                decoded.push(b' ');
                index += 1;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_engine_names() {
        assert_eq!(parse_engine("").unwrap(), SearchEngine::Auto);
        assert_eq!(parse_engine("bing").unwrap(), SearchEngine::Bing);
        assert_eq!(parse_engine("Google").unwrap(), SearchEngine::Google);
        assert_eq!(parse_engine("ddg").unwrap(), SearchEngine::DuckDuckGo);
        assert_eq!(parse_engine("DDG").unwrap(), SearchEngine::DuckDuckGo);
        assert_eq!(
            parse_engine("duckduckgo").unwrap(),
            SearchEngine::DuckDuckGo
        );
        let error = parse_engine("yandex").unwrap_err();
        assert!(
            error.contains("use auto|bing|ddg|duckduckgo|google"),
            "{error}"
        );
    }

    #[test]
    fn auto_orders_bing_before_duckduckgo() {
        assert_eq!(
            engine_order(SearchEngine::Auto),
            [SearchEngine::Bing, SearchEngine::DuckDuckGo]
        );
        assert_eq!(engine_order(SearchEngine::Bing), [SearchEngine::Bing]);
        assert_eq!(engine_order(SearchEngine::Google), [SearchEngine::Google]);
        assert_eq!(
            engine_order(SearchEngine::DuckDuckGo),
            [SearchEngine::DuckDuckGo]
        );
    }

    #[test]
    fn exhausted_budget_aggregates_failures_without_network() {
        let opts = FetchOptions {
            timeout_ms: 0,
            ..FetchOptions::default()
        };
        let failures = web_search("q", 10, "en", SearchEngine::Auto, 1, &opts).unwrap_err();
        assert_eq!(failures.len(), 2, "{failures:?}");
        assert!(
            failures[0].starts_with("Bing: ") && failures[0].contains("budget"),
            "{failures:?}"
        );
        assert!(failures[1].starts_with("DuckDuckGo: "), "{failures:?}");
        for (engine, prefix) in [
            (SearchEngine::Bing, "Bing: "),
            (SearchEngine::Google, "Google: "),
            (SearchEngine::DuckDuckGo, "DuckDuckGo: "),
        ] {
            let failures = web_search("q", 10, "en", engine, 1, &opts).unwrap_err();
            assert_eq!(failures.len(), 1, "{engine:?}: {failures:?}");
            assert!(failures[0].starts_with(prefix), "{engine:?}: {failures:?}");
        }
    }

    #[test]
    fn google_request_keeps_legacy_url() {
        let token = CseToken {
            token: "tok".to_string(),
            lib_version: "v1".to_string(),
            fetched: Instant::now(),
        };
        assert_eq!(
            cse_element_url("cx:1", &token, "rust lang", 10, "en"),
            "https://cse.google.com/cse/element/v1?rsz=filtered_cse&num=10&hl=en&source=gcsc&cselibv=v1&cx=cx%3A1&q=rust%20lang&safe=off&cse_tok=tok&exp=&callback=google.search.cse.api1&rurl="
        );
    }

    #[test]
    fn page_beyond_one_is_bing_only() {
        let opts = FetchOptions::default();
        for engine in [
            SearchEngine::Auto,
            SearchEngine::Google,
            SearchEngine::DuckDuckGo,
        ] {
            let failures = web_search("q", 10, "en", engine, 2, &opts).unwrap_err();
            assert!(
                failures[0].contains("page 2 is supported only with engine bing"),
                "{engine:?}: {failures:?}"
            );
            assert_eq!(failures.len(), 1);
        }
        // page 상한(10)으로 잘라 오류 문구에도 10이 남는다
        let failures = web_search("q", 10, "en", SearchEngine::DuckDuckGo, 99, &opts).unwrap_err();
        assert!(
            failures[0].contains("page 10 is supported only with engine bing"),
            "{failures:?}"
        );
    }

    #[test]
    fn parses_duckduckgo_post_and_redirect_links() {
        let html = concat!(
            "<div class=\"result results_links\"><a rel=\"nofollow\" class=\"result__a\" href=\"https://docs.rs/ureq/\">ureq - <b>Rust</b></a>",
            "<a class=\"result__snippet\" href=\"https://docs.rs/ureq/\">A <b>simple</b> HTTP client. It&#x27;s   fast.</a></div>",
            "<div class=\"result result--ad\"><a class=\"result__a\" href=\"https://duckduckgo.com/y.js?ad=1\">Ad</a></div>",
            "<div class=\"result\"><a class=\"result__a\" href=\"//duckduckgo.com/l/?uddg=https%3A%2F%2Fex.com%2Fa%3Fb%3D1&amp;rut=x\">Second</a></div>",
        );
        let hits = parse_duckduckgo(html, 10);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "ureq - Rust");
        assert_eq!(hits[0].url, "https://docs.rs/ureq/");
        assert_eq!(hits[0].snippet, "A simple HTTP client. It's fast.");
        assert_eq!(hits[1].url, "https://ex.com/a?b=1");
        assert_eq!(parse_duckduckgo(html, 1).len(), 1);
    }

    #[test]
    fn decodes_percent_sequences() {
        assert_eq!(percent_decode("a%20b+c%ZZ%E2%9C%93"), "a b c%ZZ✓");
    }

    #[test]
    fn exhausted_budget_fails_without_network() {
        let opts = FetchOptions::default();
        let error = budget_options(&opts, Some(Instant::now())).unwrap_err();
        assert!(error.contains("budget"), "{error}");
    }
}

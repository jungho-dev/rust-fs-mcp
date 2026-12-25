//! google.rs
//! core::web::search::google
//!
//! Google Programmable Search through the cse.google.com element endpoint, reachable where only
//! Google domains are allowed. Tokens are cached per engine id and refreshed once when rejected.
//! When every id failed, auto rests Google like an engine that refused, except when each id only
//! turned the query down (HTTP 400): another query can still work.
//!

use super::super::fallback::percent_encode;
use super::super::http::{FetchedPage, http_fetch};
use super::{
    CseToken, EngineFailure, FailureKind, SearchBackends, SearchHit, SearchRequest, budget_options,
};
use crate::core::cancel::current_cancel_flag;
use crate::core::config::settings::settings;
use serde_json::Value;
use std::sync::PoisonError;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

// 웹 전체 검색 공개 CSE 엔진 id (앞에서부터 시도)
pub(super) const GOOGLE_CSE_IDS: [&str; 3] = [
    "partner-pub-8993703457585266:4862972284",
    "partner-pub-5956360965567042:9380749580",
    "partner-pub-7364574998956639:7193898547",
];
const CSE_TOKEN_TTL: Duration = Duration::from_secs(600);

// 1. Search -------------------------------------------------------------------
// 토큰 거부·만료는 새 토큰으로 1회 재시도, 그래도 실패하면 다음 엔진 id.
// 연결 자체가 막히거나 사용량 제한이면 다른 id도 같은 호스트라 바로 끝낸다.
pub(super) fn search_google(
    backends: &SearchBackends,
    request: SearchRequest,
) -> Result<Vec<SearchHit>, EngineFailure> {
    // 1) 403 자동 재요청 없는 프로필 UA
    let web = &settings().web;
    let mut opts = request.opts.clone();
    if cfg!(feature = "web-wreq") && web.transport == "wreq" {
        let major = if web.profile == "chrome148" { 149 } else { 148 };
        opts.user_agent = format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{major}.0.0.0 Safari/537.36"
        );
    }
    let request = SearchRequest {
        opts: &opts,
        ..request
    };

    // 2) 엔진 id별 시도
    let mut last_error = String::new();
    let mut is_bad_query = true;
    'ids: for (index, cx) in GOOGLE_CSE_IDS.into_iter().enumerate() {
        for refresh in [false, true] {
            let attempt = cse_token(backends, cx, refresh, request)
                .and_then(|token| cse_query(backends, cx, &token, request));
            let failure = match attempt {
                Ok(hits) => return Ok(hits),
                Err(failure) => failure,
            };
            if failure.kind == FailureKind::Refused {
                backends
                    .cse_tokens
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(cx);
            }
            // 답은 했지만 한 id가 끝까지 실패한 뒤의 시간 부족
            let is_late = matches!(
                failure.kind,
                FailureKind::OutOfTime | FailureKind::Unreachable
            );
            if is_late && index > 0 {
                break 'ids;
            }
            if !matches!(failure.kind, FailureKind::Other | FailureKind::BadQuery) {
                return Err(failure);
            }
            is_bad_query &= failure.kind == FailureKind::BadQuery;
            last_error = failure.reason;
        }
    }

    // 3) 모든 id의 실패는 거부처럼 휴지, 취소와 검색어 거절은 제외
    let is_cancelled = current_cancel_flag().is_some_and(|flag| flag.load(Ordering::Relaxed));
    Err(EngineFailure {
        reason: last_error,
        kind: match (is_cancelled, is_bad_query) {
            (true, _) => FailureKind::Other,
            (false, true) => FailureKind::BadQuery,
            (false, false) => FailureKind::Refused,
        },
    })
}
fn cse_token(
    backends: &SearchBackends,
    cx: &'static str,
    refresh: bool,
    request: SearchRequest,
) -> Result<CseToken, EngineFailure> {
    // 1) 캐시 적중
    let cache = &backends.cse_tokens;
    if !refresh
        && let Some(cached) = cache.lock().unwrap_or_else(PoisonError::into_inner).get(cx)
        && cached.fetched.elapsed() < CSE_TOKEN_TTL
    {
        return Ok(cached.clone());
    }

    // 2) cse.js에서 토큰·라이브러리 버전 추출
    let url = format!("{}/cse.js?cx={}", backends.google_url, percent_encode(cx));
    let page = fetch_google_page(&url, "cse.js", request).map_err(|failure| EngineFailure {
        // 검색어가 없는 요청의 400은 id 문제
        kind: match failure.kind {
            FailureKind::BadQuery => FailureKind::Other,
            kind => kind,
        },
        ..failure
    })?;
    let script = page.body_text();
    let quoted_value = |key: &str| {
        let start = script.find(&format!("\"{key}\""))?;
        let rest = &script[start + key.len() + 2..];
        let open = rest.find('"')? + 1;
        let close = rest[open..].find('"')?;
        Some(rest[open..open + close].to_string())
    };
    let token =
        quoted_value("cse_token").ok_or_else(|| "cse.js carried no cse_token".to_string())?;
    let fresh = CseToken {
        token,
        lib_version: quoted_value("cselibVersion").unwrap_or_default(),
        fetched: Instant::now(),
    };
    cache
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(cx, fresh.clone());
    Ok(fresh)
}
fn cse_query(
    backends: &SearchBackends,
    cx: &str,
    token: &CseToken,
    request: SearchRequest,
) -> Result<Vec<SearchHit>, EngineFailure> {
    // 1) JSONP 요청 (exp·rurl·callback은 빈 값이라도 있어야 403을 피한다)
    let url = format!(
        "{}/cse/element/v1?rsz=filtered_cse&num={}&hl={}&source=gcsc&cselibv={}&cx={}&q={}&safe=off&cse_tok={}&exp=&callback=google.search.cse.api1&rurl=",
        backends.google_url,
        request.count,
        percent_encode(request.lang),
        percent_encode(&token.lib_version),
        percent_encode(cx),
        percent_encode(request.query),
        percent_encode(&token.token)
    );
    let page = fetch_google_page(&url, "element search", request)?;

    // 2) JSONP 껍질 제거 후 파싱
    let body = page.body_text();
    let json_text = body
        .find('(')
        .zip(body.rfind(')'))
        .filter(|(open, close)| open < close)
        .map(|(open, close)| &body[open + 1..close])
        .ok_or_else(|| "element search returned no JSONP payload".to_string())?;
    let payload: Value = serde_json::from_str(json_text)
        .map_err(|error| format!("element search returned invalid JSON: {error}"))?;
    if let Some(error) = payload.get("error") {
        let kind = match error["code"].as_i64() {
            Some(429) => FailureKind::Refused,
            Some(400) => FailureKind::BadQuery,
            _ => FailureKind::Other,
        };
        return Err(EngineFailure {
            reason: format!("element search error: {error}"),
            kind,
        });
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
        .take(request.count)
        .collect();
    Ok(hits)
}
// 429와 HTML 차단 페이지는 사용량 제한, JSON 본문의 403은 토큰 거부, 400은 검색어 거절
fn fetch_google_page(
    url: &str,
    label: &str,
    request: SearchRequest,
) -> Result<FetchedPage, EngineFailure> {
    let budgeted = budget_options(request.opts, request.deadline)?;
    let page = http_fetch(url, &budgeted, false)?;
    if page.status < 400 {
        return Ok(page);
    }
    let blocked = page.status == 403 && page.is_html();
    let detail = if blocked { " (block page)" } else { "" };
    let kind = if blocked || page.status == 429 {
        FailureKind::Refused
    } else if page.status == 400 {
        FailureKind::BadQuery
    } else {
        FailureKind::Other
    };
    Err(EngineFailure {
        reason: format!("{label} returned HTTP {}{detail}", page.status),
        kind,
    })
}

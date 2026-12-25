//! duckduckgo.rs
//! core::web::search::duckduckgo
//!
//! DuckDuckGo HTML results through the form POST of html.duckduckgo.com.
//!

use super::super::challenge::is_duckduckgo_challenge;
use super::super::fallback::percent_encode;
use super::super::http::http_post_form;
use super::{
    EngineFailure, FailureKind, SearchBackends, SearchHit, SearchRequest, UNRECOGNIZED_PAGE,
    attribute_value, budget_options, check_refusal, decode_entities, inline_text,
};

// 1. Search -------------------------------------------------------------------
// GET은 연속 호출 시 봇 챌린지(anomaly)로 가기 쉬워 폼 POST를 쓴다.
pub(super) fn search_duckduckgo(
    backends: &SearchBackends,
    request: SearchRequest,
) -> Result<Vec<SearchHit>, EngineFailure> {
    let region = if request.lang.eq_ignore_ascii_case("ko") {
        "kr-kr"
    } else {
        ""
    };
    let form = format!("q={}&b=&kl={region}", percent_encode(request.query));
    let budgeted = budget_options(request.opts, request.deadline)?;
    let page = http_post_form(
        &backends.duckduckgo_url,
        &form,
        "https://html.duckduckgo.com/",
        &budgeted,
        false,
    )?;
    let html = page.body_text();
    if is_duckduckgo_challenge(&html.to_ascii_lowercase()) {
        return Err(EngineFailure {
            reason: format!("HTTP {} with a bot challenge (anomaly page)", page.status),
            kind: FailureKind::Refused,
        });
    }
    check_refusal(&page)?;
    let hits = parse_duckduckgo(&html, request.count);
    if !hits.is_empty() {
        return Ok(hits);
    }
    if html.contains("no-results") {
        return Ok(hits);
    }
    Err(UNRECOGNIZED_PAGE.to_string().into())
}
// result__a 링크·result__snippet 쌍. 광고(y.js) 제외, GET 형식 uddg 리다이렉트 해제.
pub(super) fn parse_duckduckgo(html: &str, count: usize) -> Vec<SearchHit> {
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
            .map_or("", |(inner, _)| inner);
        let snippet = block
            .split_once("class=\"result__snippet\"")
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or("", |(inner, _)| inner);
        hits.push(SearchHit {
            title: inline_text(title),
            url,
            snippet: inline_text(snippet),
        });
        if hits.len() >= count {
            break;
        }
    }
    hits
}
// %XX와 + 디코딩 (잘못된 시퀀스는 원문 유지)
pub(super) fn percent_decode(text: &str) -> String {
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

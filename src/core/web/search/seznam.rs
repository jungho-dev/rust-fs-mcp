//! seznam.rs
//! core::web::search::seznam
//!
//! Seznam, a Czech engine with its own index: English and site: queries work, Korean finds nothing.
//! Class names are build hashes, so parsing relies on the data-e-a markers only.
//!

use super::super::fallback::percent_encode;
use super::super::http::http_fetch;
use super::{
    EngineFailure, FailureKind, SearchBackends, SearchHit, SearchRequest, UNRECOGNIZED_PAGE,
    attribute_value, budget_options, check_refusal, decode_entities, inline_text,
};

// 1. Search -------------------------------------------------------------------
pub(super) fn search_seznam(
    backends: &SearchBackends,
    request: SearchRequest,
) -> Result<Vec<SearchHit>, EngineFailure> {
    let url = format!(
        "{}/?q={}",
        backends.seznam_url,
        percent_encode(request.query)
    );
    let budgeted = budget_options(request.opts, request.deadline)?;
    let page = http_fetch(&url, &budgeted, false)?;
    let html = page.body_text();

    // 특정 질의에만 뜨는 캡차라 엔진 휴지 없음
    if html.contains("nejste robot") && page.status == 429 {
        return Err(EngineFailure {
            reason: format!("HTTP {} with a captcha page for this query", page.status),
            kind: FailureKind::Other,
        });
    }
    check_refusal(&page)?;
    let hits = parse_seznam(&html, request.count);
    if hits.is_empty() && !html.contains("jsem nic nenašel") {
        return Err(UNRECOGNIZED_PAGE.to_string().into());
    }
    Ok(hits)
}
// 제목 링크(heading)와 주소 링크(reference) 뒤 첫 글 구간
pub(super) fn parse_seznam(html: &str, count: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    for block in html.split("data-e-a=\"heading\"").skip(1) {
        let Some(href) = attribute_value(block, "href=\"") else {
            continue;
        };
        let url = decode_entities(href);
        if !url.starts_with("http") {
            continue;
        }
        let title = block
            .split_once('>')
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or("", |(inner, _)| inner);
        let snippet = block
            .split_once("data-e-a=\"reference\"")
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or("", |(_, rest)| rest.split("<a ").next().unwrap_or(rest));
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

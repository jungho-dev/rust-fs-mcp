//! yandex.rs
//! core::web::search::yandex
//!
//! Yandex without a key: the light site-search page in whole-web mode first, the main search page
//! second. The site search needs any registered search box id, so SITE_SEARCH_IDS are
//! interchangeable; the main page needs none but asks for a captcha after a query or two.
//!

use super::super::fallback::percent_encode;
use super::super::http::http_fetch;
use super::{
    EngineFailure, FailureKind, SearchBackends, SearchHit, SearchRequest, UNRECOGNIZED_PAGE,
    attribute_value, budget_options, check_refusal, decode_entities, inline_text,
};

// 웹 전체 검색(web=1)이 되는 공개 검색창 id (앞에서부터 시도)
pub(super) const SITE_SEARCH_IDS: [&str; 4] = ["2388317", "1000000", "2000000", "1"];

// 1. Search -------------------------------------------------------------------
// 같은 호스트라 연결 실패는 바로 끝낸다.
pub(super) fn search_yandex(
    backends: &SearchBackends,
    request: SearchRequest,
) -> Result<Vec<SearchHit>, EngineFailure> {
    let query = percent_encode(&translate_or(request.query));

    // 1) 사이트 검색창
    let mut site_failure = EngineFailure::from("no search box id works".to_string());
    for id in SITE_SEARCH_IDS {
        let url = format!(
            "{}/search/site/?searchid={id}&web=1&text={query}",
            backends.yandex_url
        );
        match fetch_hits(&url, request) {
            Ok(Some(hits)) => return Ok(hits),
            Ok(None) => {}
            Err(failure) => {
                site_failure = failure;
                break;
            }
        }
    }
    if matches!(
        site_failure.kind,
        FailureKind::Unreachable | FailureKind::OutOfTime
    ) {
        return Err(site_failure);
    }

    // 2) 본 검색
    let url = format!("{}/search/?text={query}", backends.yandex_url);
    match fetch_hits(&url, request) {
        Ok(hits) => Ok(hits.unwrap_or_default()),
        Err(failure) => Err(EngineFailure {
            reason: format!(
                "site search: {}; main search: {}",
                site_failure.reason, failure.reason
            ),
            kind: failure.kind,
        }),
    }
}
// Yandex 는 OR 를 모르므로 따옴표 밖의 OR 를 같은 뜻의 | 로
pub(super) fn translate_or(query: &str) -> String {
    let mut parts = Vec::new();
    for (index, part) in query.split('"').enumerate() {
        let is_quoted = index % 2 == 1;
        if is_quoted {
            parts.push(part.to_string());
            continue;
        }
        let words: Vec<&str> = part
            .split(' ')
            .map(|word| if word == "OR" { "|" } else { word })
            .collect();
        parts.push(words.join(" "));
    }
    parts.join("\"")
}
// 없는 검색창 id는 None
fn fetch_hits(url: &str, request: SearchRequest) -> Result<Option<Vec<SearchHit>>, EngineFailure> {
    let budgeted = budget_options(request.opts, request.deadline)?;
    let page = http_fetch(url, &budgeted, false)?;
    check_refusal(&page)?;
    let html = page.body_text();
    let hits = parse_yandex(&html, request.count);
    if !hits.is_empty() || html.contains("there are no results for this search") {
        return Ok(Some(hits));
    }
    if html.contains("/checkcaptcha") || page.final_url.contains("/showcaptcha") {
        return Err(EngineFailure {
            reason: format!("HTTP {} with a captcha page", page.status),
            kind: FailureKind::Refused,
        });
    }
    if html.contains("This search box does not exist") {
        return Ok(None);
    }
    Err(UNRECOGNIZED_PAGE.to_string().into())
}
// 사이트 검색(b-serp-item)과 본 검색(Organic) 마크업 공용, 광고(yabs) 제외
pub(super) fn parse_yandex(html: &str, count: usize) -> Vec<SearchHit> {
    let (title_mark, text_mark) = if html.contains("b-serp-item__title-link") {
        ("b-serp-item__title-link", "b-serp-item__text\"")
    } else {
        ("OrganicTitle-Link ", "OrganicTextContent\"")
    };
    let mut hits = Vec::new();
    for block in html.split(title_mark).skip(1) {
        let Some(href) = attribute_value(block, "href=\"") else {
            continue;
        };
        let url = decode_entities(href);
        if !url.starts_with("http") || url.contains("//yabs.yandex.") {
            continue;
        }
        let title = block
            .split_once('>')
            .and_then(|(_, rest)| rest.split_once("</a>"))
            .map_or("", |(inner, _)| inner);
        let snippet = block
            .split_once(text_mark)
            .and_then(|(_, rest)| rest.split_once('>'))
            .and_then(|(_, rest)| rest.split_once("</div>"))
            .map_or("", |(inner, _)| inner);
        hits.push(SearchHit {
            title: inline_text(title),
            url,
            snippet: inline_text(&snippet.replace("</br>", " ")),
        });
        if hits.len() >= count {
            break;
        }
    }
    hits
}

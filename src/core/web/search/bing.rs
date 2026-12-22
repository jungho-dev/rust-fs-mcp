//! bing.rs
//! core::web::search::bing
//!
//! Bing HTML SERP backend for web-search: URL builder with page offsets, GET fetch through the
//! shared deadline budget, and a dependency-free parser for `li.b_algo` blocks with `ck/a`
//! redirect decoding. Ads and non-http links are dropped; malformed blocks are skipped.
//!

use super::{MAX_SEARCH_PAGES, MAX_SEARCH_RESULTS, SearchHit, fetch_within};
use crate::core::html::html_to_text;
use crate::core::web::fallback::percent_encode;
use crate::core::web::http::FetchOptions;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use std::time::Instant;

// 1. Bing HTML ----------------------------------------------------------------
fn bing_search_url(query: &str, count: usize, lang: &str, page: usize) -> String {
    let count = count.clamp(1, MAX_SEARCH_RESULTS);
    let page = page.clamp(1, MAX_SEARCH_PAGES);
    let first = (page - 1) * 10 + 1;
    let query = percent_encode(query);
    let lang = percent_encode(lang);

    // page offset requires FORM, no count
    if page == 1 {
        return format!(
            "https://www.bing.com/search?q={query}&setlang={lang}&count={count}&first=1"
        );
    }
    format!("https://www.bing.com/search?q={query}&setlang={lang}&first={first}&FORM=PERE")
}
pub(super) fn search_bing(
    query: &str,
    count: usize,
    lang: &str,
    page: usize,
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<Vec<SearchHit>, String> {
    let url = bing_search_url(query, count, lang, page);
    let response = fetch_within(&url, opts, deadline)?;
    if response.status >= 400 {
        return Err(format!("Bing search returned HTTP {}", response.status));
    }
    let count = count.clamp(1, MAX_SEARCH_RESULTS);
    Ok(parse_bing(&response.body_text(), count))
}

// 2. SERP parser --------------------------------------------------------------
fn parse_bing(html: &str, count: usize) -> Vec<SearchHit> {
    let mut hits = Vec::new();
    let mut cursor = 0;
    while hits.len() < count {
        let Some(open) = find_tag(html, cursor, "li", false) else {
            break;
        };
        let Some(tag_stop) = tag_end(html, open) else {
            break;
        };
        let attrs = tag_attrs(&html[open..tag_stop]);
        let class = attrs
            .iter()
            .find(|(name, _)| name == "class")
            .map_or("", |(_, value)| value.as_str());
        let ad = class
            .split_whitespace()
            .any(|part| part.starts_with("b_ad"));
        let result = class.split_whitespace().any(|part| part == "b_algo");
        if !ad && !result {
            cursor = tag_stop;
            continue;
        }
        let (block_end, next) = match matching_close(html, tag_stop, "li") {
            Some(close) => (close, tag_end(html, close).unwrap_or(html.len())),
            None => (html.len(), html.len()),
        };
        cursor = next;
        if ad {
            continue;
        }
        if let Some(hit) = parse_bing_block(&html[tag_stop..block_end]) {
            hits.push(hit);
        }
    }
    hits
}
fn parse_bing_block(block: &str) -> Option<SearchHit> {
    let h2 = find_tag(block, 0, "h2", false)?;
    let h2_inner = tag_end(block, h2)?;
    let h2_close = find_tag(block, h2_inner, "h2", true)?;
    let anchor = find_tag(block, h2_inner, "a", false)?;
    if anchor >= h2_close {
        return None;
    }
    let anchor_stop = tag_end(block, anchor)?;
    let attrs = tag_attrs(&block[anchor..anchor_stop]);
    let href = attrs
        .iter()
        .find(|(name, _)| name == "href")
        .map_or("", |(_, value)| value.as_str());
    if href.is_empty() {
        return None;
    }
    let url = bing_result_url(href)?;
    let anchor_close = find_tag(block, anchor_stop, "a", true)?.min(h2_close);
    let title = html_to_text(&block[anchor_stop..anchor_close])
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let snippet = snippet_text(block);
    Some(SearchHit {
        title,
        url,
        snippet,
    })
}
fn bing_result_url(href: &str) -> Option<String> {
    let href = super::decode_entities(href.trim());
    let parts = href_parts(&href)?;
    let host = parts.host.to_ascii_lowercase();
    if matches!(host.as_str(), "duckduckgo.com" | "www.duckduckgo.com") && parts.path == "/y.js" {
        return None;
    }
    if matches!(host.as_str(), "bing.com" | "www.bing.com") {
        if parts.path == "/aclick" {
            return None;
        }
        if parts.path == "/ck/a" {
            let encoded = super::percent_decode(query_param(parts.query, "u")?);
            let decoded = URL_SAFE_NO_PAD.decode(encoded.strip_prefix("a1")?).ok()?;
            let target = String::from_utf8(decoded).ok()?;
            return http_url(target);
        }
    }
    Some(href)
}
struct HrefParts<'a> {
    host: &'a str,
    path: &'a str,
    query: &'a str,
}
fn href_parts(href: &str) -> Option<HrefParts<'_>> {
    let (scheme, rest) = href.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            host
        }
        Some(_) => return None,
        None => authority,
    };
    if host.is_empty() {
        return None;
    }
    let tail = &rest[authority_end..];
    let end = tail.find('#').unwrap_or(tail.len());
    let (path, query) = tail[..end].split_once('?').unwrap_or((&tail[..end], ""));
    Some(HrefParts { host, path, query })
}
fn query_param<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name == key).then_some(value)
    })
}
fn http_url(url: String) -> Option<String> {
    let lower = url.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        Some(url)
    } else {
        None
    }
}
fn snippet_text(block: &str) -> String {
    let mut cursor = 0;
    while let Some(open) = find_tag(block, cursor, "p", false) {
        let Some(stop) = tag_end(block, open) else {
            break;
        };
        let attrs = tag_attrs(&block[open..stop]);
        let class = attrs
            .iter()
            .find(|(name, _)| name == "class")
            .map_or("", |(_, value)| value.as_str());
        let lineclamp = class
            .split_whitespace()
            .any(|part| part.starts_with("b_lineclamp") || part.starts_with("b_snippet"));
        if lineclamp {
            let inner = matching_close(block, stop, "p")
                .map_or(&block[stop..], |close| &block[stop..close]);
            return clean_snippet(inner);
        }
        cursor = stop;
    }
    let mut cursor = 0;
    while let Some(open) = find_tag(block, cursor, "div", false) {
        let Some(stop) = tag_end(block, open) else {
            break;
        };
        let attrs = tag_attrs(&block[open..stop]);
        let class = attrs
            .iter()
            .find(|(name, _)| name == "class")
            .map_or("", |(_, value)| value.as_str());
        let caption = class
            .split_whitespace()
            .any(|part| part.starts_with("b_caption") || part.starts_with("b_snippet"));
        if caption {
            let inner = matching_close(block, stop, "div")
                .map_or(&block[stop..], |close| &block[stop..close]);
            return clean_snippet(inner);
        }
        cursor = stop;
    }
    String::new()
}
fn clean_snippet(inner: &str) -> String {
    let mut kept = inner;
    let mut cursor = 0;
    while let Some(anchor) = find_tag(inner, cursor, "a", false) {
        let Some(stop) = tag_end(inner, anchor) else {
            break;
        };
        let attrs = tag_attrs(&inner[anchor..stop]);
        let class = attrs
            .iter()
            .find(|(name, _)| name == "class")
            .map_or("", |(_, value)| value.as_str());
        if class
            .split_whitespace()
            .any(|part| part == "b_algoReadMore")
        {
            kept = &inner[..anchor];
            break;
        }
        cursor = stop;
    }
    html_to_text(kept)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

// 3. Shared helpers -----------------------------------------------------------
fn find_tag(html: &str, from: usize, name: &str, closing: bool) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut index = from;
    while index < bytes.len() {
        if bytes[index] != b'<' {
            index += 1;
            continue;
        }
        let tag_start = index;
        let mut cursor = index + 1;
        if closing {
            if bytes.get(cursor) != Some(&b'/') {
                index = tag_start + 1;
                continue;
            }
            cursor += 1;
        }
        let matched = bytes
            .get(cursor..cursor + name.len())
            .is_some_and(|slice| slice.eq_ignore_ascii_case(name.as_bytes()));
        if matched {
            let after = bytes.get(cursor + name.len()).copied();
            let boundary =
                after.is_none_or(|byte| byte.is_ascii_whitespace() || byte == b'>' || byte == b'/');
            if boundary {
                return Some(tag_start);
            }
        }
        index = tag_start + 1;
    }
    None
}
fn tag_end(html: &str, tag_start: usize) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut quote: Option<u8> = None;
    let mut index = tag_start + 1;
    while index < bytes.len() {
        let byte = bytes[index];
        match quote {
            Some(open) if byte == open => quote = None,
            Some(_) => {}
            None if byte == b'"' || byte == b'\'' => quote = Some(byte),
            None if byte == b'>' => return Some(index + 1),
            None => {}
        }
        index += 1;
    }
    None
}
fn tag_attrs(tag: &str) -> Vec<(String, String)> {
    let bytes = tag.as_bytes();
    let mut attrs = Vec::new();
    let mut index = 1;
    while index < bytes.len()
        && !bytes[index].is_ascii_whitespace()
        && bytes[index] != b'>'
        && bytes[index] != b'/'
    {
        index += 1;
    }
    while index < bytes.len() {
        while index < bytes.len() && (bytes[index].is_ascii_whitespace() || bytes[index] == b'/') {
            index += 1;
        }
        if index >= bytes.len() || bytes[index] == b'>' {
            break;
        }
        let name_start = index;
        while index < bytes.len()
            && !bytes[index].is_ascii_whitespace()
            && bytes[index] != b'='
            && bytes[index] != b'>'
            && bytes[index] != b'/'
        {
            index += 1;
        }
        if index == name_start {
            index += 1;
            continue;
        }
        let name = tag[name_start..index].to_ascii_lowercase();
        while index < bytes.len() && bytes[index].is_ascii_whitespace() {
            index += 1;
        }
        let mut value = String::new();
        if index < bytes.len() && bytes[index] == b'=' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_whitespace() {
                index += 1;
            }
            if index < bytes.len() && (bytes[index] == b'"' || bytes[index] == b'\'') {
                let quote = bytes[index];
                index += 1;
                let value_start = index;
                while index < bytes.len() && bytes[index] != quote {
                    index += 1;
                }
                value = tag[value_start..index].to_string();
                index = (index + 1).min(bytes.len());
            } else {
                let value_start = index;
                while index < bytes.len()
                    && !bytes[index].is_ascii_whitespace()
                    && bytes[index] != b'>'
                {
                    index += 1;
                }
                value = tag[value_start..index].to_string();
            }
        }
        attrs.push((name, value));
    }
    attrs
}
fn matching_close(html: &str, from: usize, name: &str) -> Option<usize> {
    let bytes = html.as_bytes();
    let mut depth = 1usize;
    let mut cursor = from;
    while cursor < bytes.len() {
        let offset = bytes[cursor..].iter().position(|byte| *byte == b'<')?;
        let tag_start = cursor + offset;
        let rest = &html[tag_start..];
        let rest_bytes = rest.as_bytes();
        let closing = rest_bytes.get(1) == Some(&b'/');
        let name_start = if closing { 2 } else { 1 };
        let name_end = name_start + name.len();
        let matched = rest_bytes
            .get(name_start..name_end)
            .is_some_and(|slice| slice.eq_ignore_ascii_case(name.as_bytes()));
        let after = rest_bytes.get(name_end).copied();
        let boundary =
            after.is_none_or(|byte| byte.is_ascii_whitespace() || byte == b'>' || byte == b'/');
        if !matched || !boundary {
            cursor = tag_start + 1;
            continue;
        }
        if closing {
            depth -= 1;
            if depth == 0 {
                return Some(tag_start);
            }
        } else {
            depth += 1;
        }
        cursor = tag_end(html, tag_start)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_b_algo_blocks_and_ck_redirects() {
        let html = concat!(
            "<ol id=\"b_results\">",
            "<li class=\"b_algo\" data-id iid=SERP.5343>",
            "<link rel=\"stylesheet\" href=\"https://www.bing.com/rms/x.css\">",
            "<div class=\"b_tpcn\"><a class=\"tilk\" href=\"https://www.bing.com/ck/a?!&amp;&amp;p=abc&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYWdlP3E9MSZ4PTI&amp;ntb=1\"><div class=\"tptt\">Example</div></a></div>",
            "<h2><a target=\"_blank\" target=\"_blank\" href=\"https://www.bing.com/ck/a?!&amp;&amp;p=def&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYWdlP3E9MSZ4PTI&amp;ntb=1\" h=\"ID=SERP,5123.1\"><strong>Example</strong> page &amp; title</a></h2>",
            "<div class=\"b_caption\"><p class=\"b_lineclamp2\">First&nbsp;line &#0183; second line.<a target=\"_blank\" class=\"b_algoReadMore\" href=\"https://www.bing.com/ck/a\">Read more</a></p></div>",
            "</li>",
            "<li class=\"b_algo\"><div><h2><a href='https://docs.rs/ureq/'>ureq - Rust</a></h2></div></li>",
            "</ol>",
        );
        let hits = parse_bing(html, 10);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "Example page & title");
        assert_eq!(hits[0].url, "https://example.com/page?q=1&x=2");
        assert_eq!(hits[0].snippet, "First line · second line.");
        assert_eq!(hits[1].title, "ureq - Rust");
        assert_eq!(hits[1].url, "https://docs.rs/ureq/");
        assert_eq!(hits[1].snippet, "");
        assert_eq!(parse_bing(html, 1).len(), 1);
    }

    #[test]
    fn drops_ads_and_non_http_links_and_keeps_encoded_targets() {
        let html = concat!(
            "<li class=\"b_algo b_ad\"><h2><a href=\"https://ads.example.com/\">Ad</a></h2></li>",
            "<li class=\"b_algo\"><h2><a href=\"https://www.bing.com/aclick?ld=1\">Ad link</a></h2></li>",
            "<li class=\"b_algo\"><h2><a href=\"/search?q=x\">Relative</a></h2></li>",
            "<li class=\"b_algo\"><h2><a href=\"javascript:alert(1)\">Script</a></h2></li>",
            "<li class=\"b_algo\"><h2><a class=\"tilk\" href=\"https://www.bing.com/ck/a?p=1&amp;u=bm90LWEtdXJs\">Bad redirect</a></h2></li>",
            "<li class=\"b_algo\"><h2><a href=\"https://www.bing.com/ck/a?p=1&amp;u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9hJTIwYg\">Percent kept</a></h2><div class=\"b_caption\"><p class=\"b_lineclamp2\">Body <b>bold</b> &amp; more</p></div></li>",
            "<LI CLASS='b_algo'><H2><A HREF='https://ex.com/x'>Upper</A></H2><div class=\"b_snippet\">Fallback div</div></LI>",
        );
        let hits = parse_bing(html, 10);
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].title, "Percent kept");
        assert_eq!(hits[0].url, "https://example.com/a%20b");
        assert_eq!(hits[0].snippet, "Body bold & more");
        assert_eq!(hits[1].title, "Upper");
        assert_eq!(hits[1].url, "https://ex.com/x");
        assert_eq!(hits[1].snippet, "Fallback div");
    }

    #[test]
    fn keeps_normal_urls_containing_bing_redirect_text() {
        let normal = "https://example.com/?ref=bing.com/ck/a&u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYWdlP3E9MSZ4PTI";
        assert_eq!(bing_result_url(normal).as_deref(), Some(normal));
        let lookalike = "https://evil-bing.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS8";
        assert_eq!(bing_result_url(lookalike).as_deref(), Some(lookalike));
        let suffix = "https://bing.com.evil.com/ck/a?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS8";
        assert_eq!(bing_result_url(suffix).as_deref(), Some(suffix));
        let other_path = "https://www.bing.com/other?u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS8";
        assert_eq!(bing_result_url(other_path).as_deref(), Some(other_path));
        let ddg_query = "https://example.com/?ref=duckduckgo.com/y.js";
        assert_eq!(bing_result_url(ddg_query).as_deref(), Some(ddg_query));
    }

    #[test]
    fn decodes_ck_redirects_by_host_path_and_query() {
        let payload = "a1aHR0cHM6Ly9leGFtcGxlLmNvbS9wYWdlP3E9MSZ4PTI";
        let expected = Some("https://example.com/page?q=1&x=2");
        let samples = [
            format!("https://www.bing.com/ck/a?!&&p=abc&u={payload}&ntb=1"),
            format!("https://www.bing.com/ck/a?u={payload}&x=1"),
            format!("HTTPS://WWW.BING.COM/ck/a?p=1&u={payload}"),
            format!("https://bing.com/ck/a?p=1&u={payload}"),
            "https://www.bing.com/ck/a?p=1&u=%61%31aHR0cHM6Ly9leGFtcGxlLmNvbS9wYWdlP3E9MSZ4PTI"
                .to_string(),
        ];
        for sample in samples {
            assert_eq!(bing_result_url(&sample).as_deref(), expected, "{sample}");
        }
        assert_eq!(bing_result_url("https://www.bing.com/aclick?ld=1"), None);
        assert_eq!(
            bing_result_url("https://www.bing.com/ck/a?x=u=a1aHR0cHM6Ly9leGFtcGxlLmNvbS8")
                .as_deref(),
            None
        );
    }

    #[test]
    fn stops_after_unclosed_algo_block() {
        let html = concat!(
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/1\">First</a></h2>",
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/2\">Second</a></h2>",
        );
        let hits = parse_bing(html, 10);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].url, "https://ex.com/1");
        let many =
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/1\">First</a></h2>".repeat(512);
        let hits = parse_bing(&many, 10);
        assert_eq!(hits.len(), 1, "{hits:?}");
    }

    #[test]
    fn skips_malformed_and_truncated_blocks() {
        let sealed = parse_bing(
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/1\">No close",
            10,
        );
        assert!(sealed.is_empty(), "{sealed:?}");
        let truncated = concat!(
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/2\">Dangling</a></h2>",
            "<p class=\"b_lineclamp1\">cut"
        );
        let hits = parse_bing(truncated, 10);
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].title, "Dangling");
        assert_eq!(hits[0].snippet, "cut");
        let quote = parse_bing(
            "<li class=\"b_algo\"><h2><a href=\"https://ex.com/3>Unclosed</a></h2>",
            10,
        );
        assert!(quote.is_empty(), "{quote:?}");
        assert!(parse_bing("<li", 10).is_empty());
        assert!(parse_bing("", 10).is_empty());
        assert!(parse_bing(truncated, 0).is_empty());
    }

    #[test]
    fn bing_url_builds_page_offsets_and_clamps() {
        assert_eq!(
            bing_search_url("rust lang", 10, "ko", 1),
            "https://www.bing.com/search?q=rust%20lang&setlang=ko&count=10&first=1"
        );
        assert_eq!(
            bing_search_url("rust lang", 5, "en", 2),
            "https://www.bing.com/search?q=rust%20lang&setlang=en&first=11&FORM=PERE"
        );
        assert_eq!(
            bing_search_url("rust lang", 10, "en", 3),
            "https://www.bing.com/search?q=rust%20lang&setlang=en&first=21&FORM=PERE"
        );
        assert_eq!(
            bing_search_url("q", 99, "en", 99),
            "https://www.bing.com/search?q=q&setlang=en&first=91&FORM=PERE"
        );
        assert_eq!(
            bing_search_url("q", 0, "en", 0),
            "https://www.bing.com/search?q=q&setlang=en&count=1&first=1"
        );
    }
}

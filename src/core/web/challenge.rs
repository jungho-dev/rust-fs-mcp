//! challenge.rs
//! core::web::challenge
//!
//! Bot-protection detection on a fetched response: names the vendor gate (Cloudflare, Vercel,
//! AWS WAF, DataDome, Akamai, DuckDuckGo, generic JS check) from response headers and small
//! challenge bodies. Gates sent with HTTP 200 are named too: CAPTCHA pages, forms a script submits
//! by itself, and a login page that a redirect put in place of the requested address.
//! A detected gate makes callers switch to fallback sources.
//!

use super::html::html_to_text;
use super::http::{FetchMeta, FetchedPage};
use regex::Regex;
use std::sync::LazyLock;
use ureq::http::HeaderMap;

pub const CLOUDFLARE_CHALLENGE: &str = "Cloudflare JS challenge";
pub const CLOUDFLARE_RATE_LIMIT: &str = "Cloudflare rate limit";
pub const VERCEL_CHALLENGE: &str = "Vercel bot challenge";
pub const AWS_WAF_CHALLENGE: &str = "AWS WAF challenge";
pub const DATADOME_BLOCK: &str = "DataDome bot protection";
pub const AKAMAI_BLOCK: &str = "Akamai bot protection";
pub const DUCKDUCKGO_CHALLENGE: &str = "DuckDuckGo bot challenge";
pub const JS_CHALLENGE: &str = "JavaScript/cookie challenge";
pub const CAPTCHA_PAGE: &str = "CAPTCHA page";
pub const SCRIPT_CHECK: &str = "self-submitting JavaScript check";
pub const LOGIN_WALL: &str = "login page in place of the requested address";
// 본문 표지는 작은 응답에서만 본다 (대형 정상 문서의 우연한 문자열 오탐 방지)
const BODY_SCAN_LIMIT: usize = 256 * 1024;
const DATADOME_SCRIPT: &str = "captcha-delivery.com";
const CAPTCHA_SCRIPTS: [&str; 5] = [
    DATADOME_SCRIPT,
    "/recaptcha/",
    "hcaptcha.com",
    "challenges.cloudflare.com/turnstile",
    "arkoselabs.com",
];
// 관문 페이지의 보이는 글 상한 (글자 수): CAPTCHA 안내문 / 스크립트 점검
const CAPTCHA_TEXT_LIMIT: usize = 600;
const CHECK_TEXT_LIMIT: usize = 200;
// 로그인 주소의 경로 조각('-'·'_'·확장자 제외)과 호스트 첫 이름
const LOGIN_PATHS: [&str; 13] = [
    "login",
    "signin",
    "logon",
    "signon",
    "sso",
    "authwall",
    "wplogin",
    "userlogin",
    "memberlogin",
    "authorize",
    "oauth2",
    "openidconnect",
    "saml2",
];
const LOGIN_HOSTS: [&str; 6] = ["login", "signin", "sso", "auth", "accounts", "idp"];
// 로그인 뒤 돌아갈 주소를 싣는 query 이름의 앞부분
const RETURN_KEYS: [&str; 6] = ["next", "continue", "return", "redirect", "dest", "goto"];
static CAPTCHA_WORDING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(captcha|robots?|bots?|human|humanity|unusual (activity|traffic))\b").unwrap()
});
static INPUT_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<input\b[^>]*>").unwrap());
static TEXTAREA_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<textarea\b[^>]*>").unwrap());
static FORM_TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<form\b[^>]*>").unwrap());
static ANOMALY_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(form|script)\b[^>]*\banomaly\.js\b").unwrap());
static POST_METHOD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"<form\b[^>]*\bmethod\s*=\s*["']?post"#).unwrap());

// 1. Detection ----------------------------------------------------------------
pub fn detect_challenge(status: u16, headers: &HeaderMap, body: &[u8]) -> Option<&'static str> {
    let header_text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| value.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };

    // 1) 벤더가 명시한 mitigation 헤더
    if header_text("cf-mitigated") == "challenge" {
        return Some(CLOUDFLARE_CHALLENGE);
    }
    if header_text("x-vercel-mitigated") == "challenge" {
        return Some(VERCEL_CHALLENGE);
    }
    if matches!(
        header_text("x-amzn-waf-action").as_str(),
        "challenge" | "captcha"
    ) {
        return Some(AWS_WAF_CHALLENGE);
    }
    let blocked_status = matches!(status, 403 | 429 | 503);
    if blocked_status && headers.contains_key("x-datadome") {
        return Some(DATADOME_BLOCK);
    }

    // 2) server 헤더 + 차단 상태 + 챌린지 본문 표지
    if body.len() > BODY_SCAN_LIMIT {
        return None;
    }
    let text = String::from_utf8_lossy(body).to_ascii_lowercase();
    let server = header_text("server");
    // Bot Fight Mode는 정상 페이지에도 /cdn-cgi/challenge-platform/scripts/jsd 를 주입한다.
    // 챌린지 페이지에만 있는 _cf_chl_opt·"Just a moment" 제목만 표지로 쓴다.
    let challenge_title = text.contains("<title>just a moment");
    let challenge_script = text.contains("_cf_chl_opt") || text.contains("/challenge-platform/h/");
    let cloudflare_page = if blocked_status {
        challenge_title || challenge_script
    } else {
        challenge_title && challenge_script
    };
    if cloudflare_page {
        return Some(CLOUDFLARE_CHALLENGE);
    }
    if server.contains("cloudflare") && status == 429 && text.contains("error code: 1015") {
        return Some(CLOUDFLARE_RATE_LIMIT);
    }
    if server.contains("akamaighost") && status == 403 && text.contains("access denied") {
        return Some(AKAMAI_BLOCK);
    }
    if blocked_status && text.contains("enable javascript and cookies to continue") {
        return Some(JS_CHALLENGE);
    }
    if matches!(status, 401 | 403) && text.contains(DATADOME_SCRIPT) {
        return Some(DATADOME_BLOCK);
    }
    if is_duckduckgo_challenge(&text) {
        return Some(DUCKDUCKGO_CHALLENGE);
    }
    detect_disguised_gate(&text)
}
// 결과 없이 문제 양식이나 검사 스크립트의 태그만 있는 페이지 (소문자 본문)
pub(super) fn is_duckduckgo_challenge(text: &str) -> bool {
    ANOMALY_TAG.is_match(text) && !text.contains("result__a")
}
// 정상 상태 코드로 온 관문. 비싼 본문 변환은 표지 문자열이 있을 때만 한다.
fn detect_disguised_gate(text: &str) -> Option<&'static str> {
    let captcha = CAPTCHA_SCRIPTS.iter().any(|script| text.contains(script));
    let submits = text.contains("requestsubmit(") || text.contains(".submit(");
    if !captcha && !submits {
        return None;
    }
    let hidden_inputs = tags(&INPUT_TAG, text, "hidden");
    let shown_inputs = INPUT_TAG.find_iter(text).count() - hidden_inputs;
    let text_areas = TEXTAREA_TAG.find_iter(text).count() - tags(&TEXTAREA_TAG, text, "captcha");
    if shown_inputs + text_areas > 0 {
        return None;
    }
    let visible = html_to_text(text);
    let length = visible.trim().chars().count();
    if captcha && length <= CAPTCHA_TEXT_LIMIT && CAPTCHA_WORDING.is_match(&visible) {
        return Some(CAPTCHA_PAGE);
    }

    // POST 자동 전송은 로그인 연동(SAML, OIDC form_post) 형태라 제외
    let single_get_form = FORM_TAG.find_iter(text).count() == 1 && !POST_METHOD.is_match(text);
    let is_check = submits && single_get_form && hidden_inputs > 0 && length <= CHECK_TEXT_LIMIT;
    is_check.then_some(SCRIPT_CHECK)
}
// 요청하지 않은 로그인 주소로 옮겨 온 페이지 표시
// - 주소만으로 정하지 않고 비밀번호 칸·돌아갈 주소·거의 없는 글 중 하나를 확인
pub(super) fn mark_login_wall(requested: &str, mut page: FetchedPage) -> FetchedPage {
    if is_login_wall(requested, &page, false) {
        page.challenge = Some(LOGIN_WALL);
    }
    page
}
// 파일로 저장할 응답은 보관한 앞부분을 같은 기준으로 판정
pub(super) fn mark_login_file(requested: &str, mut meta: FetchMeta) -> FetchMeta {
    let is_cut = meta.bytes > meta.head.len() as u64;
    let page = FetchedPage {
        status: meta.status,
        content_type: meta.content_type.clone(),
        body: std::mem::take(&mut meta.head),
        final_url: meta.final_url.clone(),
        challenge: meta.challenge,
    };
    if is_login_wall(requested, &page, is_cut) {
        meta.challenge = Some(LOGIN_WALL);
    }
    meta
}
// 잘린 본문의 적은 글은 근거 제외
fn is_login_wall(requested: &str, page: &FetchedPage, is_cut: bool) -> bool {
    let is_plain = page.challenge.is_none() && (200..300).contains(&page.status) && page.is_html();
    if !is_plain || !leads_to_login(requested, &page.final_url) {
        return false;
    }
    let html = page.body_text().to_ascii_lowercase();
    let query = page
        .final_url
        .split_once('?')
        .map_or("", |(_, query)| query);
    let carries_return = query.to_ascii_lowercase().split('&').any(|pair| {
        RETURN_KEYS
            .iter()
            .any(|key| pair.trim_start_matches('_').starts_with(key))
    });
    carries_return
        || tags(&INPUT_TAG, &html, "password") > 0
        || (!is_cut && html_to_text(&html).trim().chars().count() <= CHECK_TEXT_LIMIT)
}
fn leads_to_login(requested: &str, final_url: &str) -> bool {
    let names_login = |url: &str| {
        let address = url.split(['?', '#']).next().unwrap_or(url);
        let address = address.split_once("://").map_or(address, |(_, rest)| rest);
        let address = address.to_ascii_lowercase();
        let (host, path) = address.split_once('/').unwrap_or((&address, ""));
        let host_name = host.split('.').next().unwrap_or(host);
        LOGIN_HOSTS.contains(&host_name)
            || path.split('/').any(|part| {
                let stem = part.split('.').next().unwrap_or(part);
                LOGIN_PATHS.contains(&stem.replace(['-', '_'], "").as_str())
            })
    };
    names_login(final_url) && !names_login(requested)
}
fn tags(pattern: &Regex, text: &str, marker: &str) -> usize {
    pattern
        .find_iter(text)
        .filter(|tag| tag.as_str().contains(marker))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ureq::http::HeaderValue;

    fn headers_of(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_static(value));
        }
        headers
    }

    #[test]
    fn detects_vendor_mitigation_headers() {
        for (pairs, expected) in [
            (vec![("cf-mitigated", "challenge")], CLOUDFLARE_CHALLENGE),
            (vec![("x-vercel-mitigated", "challenge")], VERCEL_CHALLENGE),
            (vec![("x-amzn-waf-action", "captcha")], AWS_WAF_CHALLENGE),
            (vec![("x-datadome", "protected")], DATADOME_BLOCK),
        ] {
            assert_eq!(
                detect_challenge(403, &headers_of(&pairs), b""),
                Some(expected)
            );
        }
    }

    #[test]
    fn detects_challenge_bodies() {
        let cloudflare = headers_of(&[("server", "cloudflare")]);
        let page = b"<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={}</script><script src=\"/cdn-cgi/challenge-platform/h/b/orchestrate/chl\"></script></body></html>";
        assert_eq!(
            detect_challenge(403, &cloudflare, page),
            Some(CLOUDFLARE_CHALLENGE)
        );
        // 200 상태로 온 챌린지 본문도 cloudflare server 헤더가 있으면 차단으로 본다
        assert_eq!(
            detect_challenge(200, &cloudflare, page),
            Some(CLOUDFLARE_CHALLENGE)
        );
        assert_eq!(
            detect_challenge(429, &cloudflare, b"error code: 1015"),
            Some(CLOUDFLARE_RATE_LIMIT)
        );
        let akamai = headers_of(&[("server", "AkamaiGHost")]);
        assert_eq!(
            detect_challenge(403, &akamai, b"<H1>Access Denied</H1>"),
            Some(AKAMAI_BLOCK)
        );
        assert_eq!(
            detect_challenge(
                403,
                &HeaderMap::new(),
                b"Enable JavaScript and cookies to continue"
            ),
            Some(JS_CHALLENGE)
        );
    }

    #[test]
    fn detects_gates_sent_with_a_normal_status() {
        let check = br#"<html><head><title>Site</title><script>
            document.addEventListener("DOMContentLoaded", async () => { const f = document.forms[0];
            f.elements.namedItem("solution").value = "ab" + "ab"; f.requestSubmit() })</script></head>
            <body><form hidden method="GET" action="/r/post/"><input type="hidden" name="solution" />
            <input type="hidden" name="token" value="1"/></form></body></html>"#;
        assert_eq!(
            detect_challenge(200, &HeaderMap::new(), check),
            Some(SCRIPT_CHECK)
        );
        // 렌더링된 위젯의 응답 칸은 입력 칸이 아님
        let captcha = b"<html><head><title>Prove your humanity</title><script src=\"https://www.google.com/recaptcha/api.js\"></script></head><body><p>Complete the challenge below and let us know you're a real person. But not for bots.</p><textarea id=\"g-recaptcha-response\"></textarea></body></html>";
        assert_eq!(
            detect_challenge(200, &HeaderMap::new(), captcha),
            Some(CAPTCHA_PAGE)
        );
        let datadome = b"<html><title>site</title><p>Please enable JS</p><script src=\"https://ct.captcha-delivery.com/i.js\"></script></html>";
        assert_eq!(
            detect_challenge(401, &HeaderMap::new(), datadome),
            Some(DATADOME_BLOCK)
        );
    }

    #[test]
    fn detects_the_duckduckgo_challenge() {
        // 2026-12-24 응답에서 줄인 본문
        let page = b"<form id=\"challenge-form\" action=\"//duckduckgo.com/anomaly.js?sv=html&cc=sre\" method=\"POST\"><p>Unfortunately, bots use DuckDuckGo too.</p><input type=\"checkbox\" name=\"image-check_1\"></form>";
        assert_eq!(
            detect_challenge(202, &HeaderMap::new(), page),
            Some(DUCKDUCKGO_CHALLENGE)
        );
        let article = b"<p>The form has id=\"challenge-form\" and posts to anomaly.js</p><pre>&lt;form id=\"challenge-form\" action=\"//duckduckgo.com/anomaly.js\"&gt;</pre>";
        let results = b"<script src=\"/anomaly.js\"></script><a class=\"result__a\" href=\"https://a.test/\">hit</a>";
        for ordinary in [article.as_slice(), results.as_slice()] {
            assert_eq!(detect_challenge(200, &HeaderMap::new(), ordinary), None);
        }
    }

    #[test]
    fn keeps_ordinary_pages_that_use_the_same_parts() {
        let article = format!(
            "<h1>How a captcha tells a human from a bot</h1><p>{}</p><script src=\"https://hcaptcha.com/1/api.js\"></script>",
            "text ".repeat(200)
        );
        for page in [
            // 로그인 양식
            "<p>Sign in. Are you human?</p><form><input name=\"user\"><input type=\"password\"></form><script src=\"https://www.google.com/recaptcha/api.js\"></script>",
            // 글 없는 앱 껍데기
            "<div id=\"root\"></div><script src=\"https://www.google.com/recaptcha/api.js\"></script>",
            // 로그인 연동 자동 전송
            "<form method=\"post\" action=\"https://sp.test/acs\"><input type=\"hidden\" name=\"SAMLResponse\"></form><script>document.forms[0].submit()</script>",
            // 검색 양식
            "<form method=\"get\"><input name=\"q\"><input type=\"hidden\" name=\"s\"></form><script>f.submit()</script>",
            article.as_str(),
        ] {
            assert_eq!(
                detect_challenge(200, &HeaderMap::new(), page.as_bytes()),
                None,
                "{page}"
            );
        }
    }

    #[test]
    fn ignores_ordinary_responses() {
        let cloudflare = headers_of(&[("server", "cloudflare")]);
        assert_eq!(detect_challenge(200, &cloudflare, b"<html>ok</html>"), None);
        assert_eq!(detect_challenge(404, &cloudflare, b"not found"), None);
        // Bot Fight Mode jsd 주입 스크립트만 있는 정상 200·404 페이지는 챌린지가 아니다
        let injected = b"<html><head><title>Docs</title></head><body>ok<script src=\"/cdn-cgi/challenge-platform/scripts/jsd/main.js\"></script></body></html>";
        assert_eq!(detect_challenge(200, &cloudflare, injected), None);
        assert_eq!(detect_challenge(404, &cloudflare, injected), None);
        // 일반 403 본문은 벤더 판정 없이 상태 코드로만 남긴다
        assert_eq!(detect_challenge(403, &HeaderMap::new(), b"Forbidden"), None);
        // DataDome 헤더는 정상 응답에도 붙으므로 차단 상태일 때만 판정한다
        assert_eq!(
            detect_challenge(200, &headers_of(&[("x-datadome", "protected")]), b"ok"),
            None
        );
    }

    fn landed_page(final_url: &str, body: &str) -> FetchedPage {
        FetchedPage {
            status: 200,
            content_type: "text/html".to_string(),
            body: body.as_bytes().to_vec(),
            final_url: final_url.to_string(),
            challenge: None,
        }
    }
    #[test]
    fn names_a_login_page_put_in_place_of_the_requested_one() {
        let long_text = format!("<p>{}</p>", "Welcome back to the site. ".repeat(20));
        let password = format!("{long_text}<input type=\"password\">");
        let requested = "https://site.test/topic/1";
        for (final_url, body) in [
            ("https://site.test/login/?reason=closed", "<a>Skip</a>"),
            ("https://site.test/users/sign_in", password.as_str()),
            ("https://site.test/wp-login.php", password.as_str()),
            (
                "https://accounts.other.test/v3?continue=https%3A%2F%2Fsite.test%2F",
                long_text.as_str(),
            ),
        ] {
            let page = mark_login_wall(requested, landed_page(final_url, body));
            assert_eq!(page.challenge, Some(LOGIN_WALL), "{final_url}");
        }
        for (requested, final_url, body) in [
            // 로그인 페이지를 직접 요청
            (
                "https://site.test/login",
                "https://site.test/login/",
                "<p>Sign in</p>",
            ),
            // 다른 주소로 옮겨 간 짧은 페이지
            (requested, "https://site.test/topic/1/title", "<p>pong</p>"),
            (requested, "https://login-news.test/a", "<p>pong</p>"),
            // 로그인을 설명하는 문서
            (
                requested,
                "https://site.test/docs/login",
                long_text.as_str(),
            ),
        ] {
            let page = mark_login_wall(requested, landed_page(final_url, body));
            assert_eq!(page.challenge, None, "{final_url}");
        }
        let json = FetchedPage {
            content_type: "application/json".to_string(),
            ..landed_page("https://site.test/login", "{}")
        };
        assert_eq!(mark_login_wall(requested, json).challenge, None);
    }
    #[test]
    fn little_text_is_no_proof_in_a_cut_file() {
        let script = "<script>var a = 1;</script>";
        let password = format!("{script}<input type=\"password\">");
        for (final_url, head, rest, expected) in [
            ("https://site.test/docs/login", script, 1, None),
            ("https://site.test/docs/login", script, 0, Some(LOGIN_WALL)),
            (
                "https://site.test/docs/login",
                password.as_str(),
                1,
                Some(LOGIN_WALL),
            ),
            (
                "https://site.test/login?next=%2Ftopic",
                script,
                1,
                Some(LOGIN_WALL),
            ),
        ] {
            let meta = FetchMeta {
                status: 200,
                content_type: "text/html".to_string(),
                final_url: final_url.to_string(),
                bytes: head.len() as u64 + rest,
                challenge: None,
                head: head.as_bytes().to_vec(),
            };
            let marked = mark_login_file("https://site.test/topic/1", meta);
            assert_eq!(marked.challenge, expected, "{final_url} {rest}");
        }
    }
}

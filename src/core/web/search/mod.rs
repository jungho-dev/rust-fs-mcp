//! mod.rs
//! core::web::search::mod
//!
//! Search-engine backends for search-web. Auto asks Yandex, DuckDuckGo HTML, Seznam, and
//! Google Programmable Search in turn until one has hits; none needs a key. Every request of one search
//! shares one deadline, split evenly over the engines still to come.
//! Auto rests an engine that refused and a Google whose every id failed (REFUSAL_PAUSE), unless each
//! id only turned the query down (HTTP 400). It tries one that could not be reached
//! (UNREACHABLE_PAUSE) only after the others. When the first engine fails, the next one dials while
//! scouts check the connections of the rest, and an engine whose scout got no answer is not dialed
//! again. So the later engines that drop connections cost one address race together, on top of the
//! one a first engine that drops connections has cost.
//!

mod duckduckgo;
mod google;
mod seznam;
mod yandex;

use super::dial::{HOST_DROPPED, enter_redial_scope, is_redial_scope};
use super::http::{
    CONNECT_FAILED, FetchOptions, FetchWatch, FetchedPage, NO_ANSWER, RESOLVE_FAILED, probe_host,
};
use crate::core::html::html_to_text;
use duckduckgo::search_duckduckgo;
use google::search_google;
use seznam::search_seznam;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};
use yandex::search_yandex;

const REFUSAL_PAUSE: Duration = Duration::from_secs(300);
const UNREACHABLE_PAUSE: Duration = Duration::from_secs(60);
// 이보다 짧은 시도는 연결 실패로 치지 않음
const FAIR_ATTEMPT: Duration = Duration::from_secs(1);
// CSE 한 요청 결과 상한
pub const MAX_SEARCH_RESULTS: usize = 20;
const GOOGLE_CSE_URL: &str = "https://cse.google.com";
const DUCKDUCKGO_URL: &str = "https://html.duckduckgo.com/html/";
const YANDEX_URL: &str = "https://yandex.com";
const SEZNAM_URL: &str = "https://search.seznam.cz";
const UNRECOGNIZED_PAGE: &str = "unrecognized page (consent page or changed layout)";
// 색인 품질 순, 웹 전체 검색이 2027-01-01 에 끝나는 Google 은 마지막
const AUTO_ORDER: [SearchEngine; 4] = [
    SearchEngine::Yandex,
    SearchEngine::DuckDuckGo,
    SearchEngine::Seznam,
    SearchEngine::Google,
];

static BACKENDS: OnceLock<SearchBackends> = OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum SearchEngine {
    Auto,
    Google,
    DuckDuckGo,
    Yandex,
    Seznam,
}
impl SearchEngine {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Google => "Google",
            Self::DuckDuckGo => "DuckDuckGo",
            Self::Yandex => "Yandex",
            Self::Seznam => "Seznam",
        }
    }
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
    // 결과를 못 낸 다른 엔진과 사유 (Auto)
    pub failures: Vec<String>,
}
#[derive(Debug)]
pub struct SearchFailure {
    pub failures: Vec<String>,
    // 이번 검색이나 휴지 기록에서 연결하지 못한 다른 엔진
    pub unreachable: Vec<&'static str>,
}
#[derive(Clone)]
struct CseToken {
    token: String,
    lib_version: String,
    fetched: Instant,
}
// 엔진 주소와 프로세스 수명 상태
struct SearchBackends {
    auto_order: [SearchEngine; 4],
    google_url: String,
    duckduckgo_url: String,
    yandex_url: String,
    seznam_url: String,
    refusal_pause: Duration,
    unreachable_pause: Duration,
    pauses: Mutex<HashMap<SearchEngine, EnginePause>>,
    cse_tokens: Mutex<HashMap<&'static str, CseToken>>,
}
impl SearchBackends {
    fn url_of(&self, engine: SearchEngine) -> &str {
        match engine {
            SearchEngine::Auto | SearchEngine::Google => &self.google_url,
            SearchEngine::DuckDuckGo => &self.duckduckgo_url,
            SearchEngine::Yandex => &self.yandex_url,
            SearchEngine::Seznam => &self.seznam_url,
        }
    }
}
#[derive(Clone)]
struct EnginePause {
    until: Instant,
    failure: EngineFailure,
}
#[derive(Clone, Copy)]
struct SearchRequest<'a> {
    query: &'a str,
    count: usize,
    lang: &'a str,
    opts: &'a FetchOptions,
    deadline: Option<Instant>,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FailureKind {
    Refused,
    Unreachable,
    OutOfTime,
    // 이 검색어만의 거절 (HTTP 400)
    BadQuery,
    Other,
}
#[derive(Clone, Debug)]
struct EngineFailure {
    reason: String,
    kind: FailureKind,
}
impl From<String> for EngineFailure {
    fn from(reason: String) -> Self {
        let is_unreachable = [CONNECT_FAILED, NO_ANSWER, HOST_DROPPED, RESOLVE_FAILED]
            .iter()
            .any(|sentence| reason.contains(sentence));
        let kind = if is_unreachable {
            FailureKind::Unreachable
        } else {
            FailureKind::Other
        };
        Self { reason, kind }
    }
}

// 1. Search entry -------------------------------------------------------------
pub fn parse_engine(value: &str) -> Result<SearchEngine, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(SearchEngine::Auto),
        "google" => Ok(SearchEngine::Google),
        "duckduckgo" => Ok(SearchEngine::DuckDuckGo),
        "yandex" => Ok(SearchEngine::Yandex),
        "seznam" => Ok(SearchEngine::Seznam),
        other => Err(format!(
            "Unknown engine '{other}' (use auto|google|duckduckgo|yandex|seznam)"
        )),
    }
}
pub fn web_search(
    query: &str,
    count: usize,
    lang: &str,
    engine: SearchEngine,
    opts: &FetchOptions,
) -> Result<SearchOutcome, SearchFailure> {
    // 1. 요청 조건
    let backends = BACKENDS.get_or_init(|| SearchBackends {
        auto_order: AUTO_ORDER,
        google_url: GOOGLE_CSE_URL.to_string(),
        duckduckgo_url: DUCKDUCKGO_URL.to_string(),
        yandex_url: YANDEX_URL.to_string(),
        seznam_url: SEZNAM_URL.to_string(),
        refusal_pause: REFUSAL_PAUSE,
        unreachable_pause: UNREACHABLE_PAUSE,
        pauses: Mutex::new(HashMap::new()),
        cse_tokens: Mutex::new(HashMap::new()),
    });
    let request = SearchRequest {
        query,
        count: count.clamp(1, MAX_SEARCH_RESULTS),
        lang,
        opts,
        deadline: Instant::now().checked_add(Duration::from_millis(opts.timeout_ms)),
    };

    // 2. 검색 (실패면 연결하지 못한 엔진을 함께)
    let failures = match run_search(backends, engine, request) {
        Ok(outcome) => return Ok(outcome),
        Err(failures) => failures,
    };
    Err(SearchFailure {
        unreachable: list_unreachable(backends, engine, &failures),
        failures,
    })
}
// Hits of the first engine that has any; "no results" only when an engine said so itself.
fn run_search(
    backends: &SearchBackends,
    engine: SearchEngine,
    request: SearchRequest,
) -> Result<SearchOutcome, Vec<String>> {
    // 1) 휴지 상태를 반영한 엔진 순서
    let (mut queue, mut resting, mut failures) = match engine {
        SearchEngine::Auto => plan_auto(backends, request.query),
        named => (vec![named], Vec::new(), Vec::new()),
    };
    queue.extend(resting.iter().map(|(waiting, _)| *waiting));

    // 2) 결과가 나올 때까지 차례로
    let mut empty_label = None;
    let mut scouts = HashMap::new();
    for (index, &candidate) in queue.iter().enumerate() {
        resting.retain(|(waiting, _)| *waiting != candidate);
        let now = Instant::now();
        let engines_left = (queue.len() - index) as u32;
        let turn = SearchRequest {
            deadline: request
                .deadline
                .map(|shared| now + shared.saturating_duration_since(now) / engines_left),
            ..request
        };
        let scouted_drop = scouts
            .remove(&candidate)
            .and_then(|scout| await_scout(&scout, turn.deadline));
        let label = candidate.label();
        let attempt = match (scouted_drop, candidate) {
            (Some(reason), _) => Err(reason.into()),
            (None, SearchEngine::Auto | SearchEngine::Google) => search_google(backends, turn),
            (None, SearchEngine::DuckDuckGo) => search_duckduckgo(backends, turn),
            (None, SearchEngine::Yandex) => search_yandex(backends, turn),
            (None, SearchEngine::Seznam) => search_seznam(backends, turn),
        };
        let hurried = turn
            .deadline
            .is_some_and(|deadline| deadline.saturating_duration_since(now) < FAIR_ATTEMPT);
        record_attempt(backends, candidate, attempt.as_ref().err(), hurried);
        match attempt {
            Ok(hits) if !hits.is_empty() => {
                failures.extend(resting.into_iter().map(|(_, note)| note));
                return Ok(SearchOutcome {
                    engine: label,
                    hits,
                    failures,
                });
            }
            Ok(_) => {
                empty_label.get_or_insert(label);
                failures.push(format!("{label}: no results"));
            }
            Err(failure) => {
                failures.push(format!("{label}: {}", failure.reason));
                // 바로 다음 엔진은 스스로 연결
                if scouts.is_empty() {
                    let later = queue.get(index + 2..).unwrap_or_default();
                    let share = FetchOptions {
                        timeout_ms: request.opts.timeout_ms / queue.len() as u64,
                        ..request.opts.clone()
                    };
                    scouts = start_scouts(backends, later, &share);
                }
            }
        }
    }

    // 3) 결과 없음은 답한 엔진이 있을 때만
    let Some(label) = empty_label else {
        return Err(failures);
    };
    failures.retain(|note| *note != format!("{label}: no results"));
    Ok(SearchOutcome {
        engine: label,
        hits: Vec::new(),
        failures,
    })
}

// 엔진마다 연결 확인 스레드 하나, 답이 없던 엔진은 사유를 보냄
fn start_scouts(
    backends: &SearchBackends,
    engines: &[SearchEngine],
    opts: &FetchOptions,
) -> HashMap<SearchEngine, Receiver<Option<String>>> {
    let mut scouts = HashMap::new();
    for &engine in engines {
        let (url, opts) = (backends.url_of(engine).to_string(), opts.clone());
        let (sender, scout) = mpsc::channel();
        let is_redial = is_redial_scope();
        thread::spawn(move || {
            let _redial = enter_redial_scope(is_redial);
            // 먼저 끝난 검색은 결과를 받지 않음
            let _ = sender.send(probe_host(&url, &opts));
        });
        scouts.insert(engine, scout);
    }
    scouts
}
// 취소되거나 차례가 끝나면 결과 없이 반환
fn await_scout(scout: &Receiver<Option<String>>, deadline: Option<Instant>) -> Option<String> {
    let left = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
    let watch = FetchWatch::start(left.map_or(u64::MAX, |left| left.as_millis() as u64));
    watch.receive(scout).ok().flatten()
}

// 2. Engine rest --------------------------------------------------------------
// 바로 물을 엔진, 맨 뒤로 미룬 엔진과 안내, 건너뛴 엔진 안내
type AutoPlan = (Vec<SearchEngine>, Vec<(SearchEngine, String)>, Vec<String>);
fn plan_auto(backends: &SearchBackends, query: &str) -> AutoPlan {
    let has_korean = query
        .chars()
        .any(|ch| ('\u{ac00}'..='\u{d7a3}').contains(&ch));
    let now = Instant::now();
    let pauses = backends
        .pauses
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let (mut queue, mut resting, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
    for candidate in backends.auto_order {
        let label = candidate.label();

        // 한국어 색인 없음
        if candidate == SearchEngine::Seznam && has_korean {
            skipped.push(format!("{label}: skipped, it finds no Korean pages"));
            continue;
        }
        let Some(pause) = pauses.get(&candidate).filter(|pause| pause.until > now) else {
            queue.push(candidate);
            continue;
        };
        let note = format!(
            "{label}: skipped for {}s more after: {} (engine {} still tries it)",
            (pause.until - now).as_secs() + 1,
            pause.failure.reason,
            label.to_ascii_lowercase()
        );
        if pause.failure.kind == FailureKind::Refused {
            skipped.push(note);
        } else {
            resting.push((candidate, note));
        }
    }
    (queue, resting, skipped)
}
// 거부·연결 실패는 휴지 시작(더 긴 기존 휴지는 유지), 응답은 휴지 해제
fn record_attempt(
    backends: &SearchBackends,
    engine: SearchEngine,
    failure: Option<&EngineFailure>,
    hurried: bool,
) {
    let mut pauses = backends
        .pauses
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(failure) = failure else {
        pauses.remove(&engine);
        return;
    };
    let length = match failure.kind {
        FailureKind::Refused => backends.refusal_pause,
        FailureKind::Unreachable if !hurried => backends.unreachable_pause,
        _ => return,
    };
    let until = Instant::now() + length;
    if pauses.get(&engine).is_some_and(|pause| pause.until > until) {
        return;
    }
    let failure = failure.clone();
    pauses.insert(engine, EnginePause { until, failure });
}

// 이번 사유나 휴지 기록에서 연결하지 못한 엔진 (이름으로 부른 엔진은 제외)
fn list_unreachable(
    backends: &SearchBackends,
    asked: SearchEngine,
    failures: &[String],
) -> Vec<&'static str> {
    // 1. 휴지 기록
    let now = Instant::now();
    let pauses = backends
        .pauses
        .lock()
        .unwrap_or_else(PoisonError::into_inner);

    // 2. 연결하지 못한 엔진
    let mut labels = Vec::new();
    for engine in backends.auto_order {
        // 2-1. 이번 검색의 실패 사유
        let label = engine.label();
        let own_note = failures.iter().find(|note| note.starts_with(label));
        let failed_now = own_note
            .is_some_and(|note| EngineFailure::from(note.clone()).kind == FailureKind::Unreachable);

        // 2-2. 기억 중인 연결 실패
        let resting = pauses.get(&engine).is_some_and(|pause| {
            pause.until > now && pause.failure.kind == FailureKind::Unreachable
        });
        if engine != asked && (failed_now || resting) {
            labels.push(label);
        }
    }
    labels
}

// 3. Shared helpers -----------------------------------------------------------
// 공용 deadline의 남은 예산을 요청 timeout으로
fn budget_options(
    opts: &FetchOptions,
    deadline: Option<Instant>,
) -> Result<FetchOptions, EngineFailure> {
    let Some(deadline) = deadline else {
        return Ok(opts.clone());
    };
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(EngineFailure {
            reason: format!(
                "share of the {}ms search time budget exhausted",
                opts.timeout_ms
            ),
            kind: FailureKind::OutOfTime,
        });
    }
    Ok(FetchOptions {
        timeout_ms: (remaining.as_millis() as u64).max(1),
        ..opts.clone()
    })
}
// 봇 차단·사용량 제한은 거부, 나머지 non-2xx는 일반 오류
fn check_refusal(page: &FetchedPage) -> Result<(), EngineFailure> {
    let status = page.status;
    if let Some(label) = page.challenge {
        return Err(EngineFailure {
            reason: format!("HTTP {status} ({label})"),
            kind: FailureKind::Refused,
        });
    }
    if (200..300).contains(&status) {
        return Ok(());
    }
    let kind = if matches!(status, 403 | 429 | 503) {
        FailureKind::Refused
    } else {
        FailureKind::Other
    };
    Err(EngineFailure {
        reason: format!("HTTP {status}"),
        kind,
    })
}
fn attribute_value<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let start = text.find(marker)? + marker.len();
    let end = text[start..].find('"')?;
    Some(&text[start..start + end])
}
fn decode_entities(text: &str) -> String {
    text.replace("&#x27;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}
// 태그를 뺀 한 줄 텍스트
fn inline_text(html: &str) -> String {
    let text = html_to_text(html);
    let words: Vec<&str> = text.split_whitespace().collect();
    words.join(" ")
}

#[cfg(test)]
mod tests {
    use super::super::http::{classify_detail, resolve_and_check};
    use super::duckduckgo::{parse_duckduckgo, percent_decode};
    use super::google::GOOGLE_CSE_IDS;
    use super::seznam::parse_seznam;
    use super::yandex::{SITE_SEARCH_IDS, parse_yandex, translate_or};
    use super::*;
    use crate::core::cancel::enter_cancel_scope;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use std::thread;

    // (상태, content-type, 본문)
    type Reply = (u16, &'static str, &'static str);

    const TOKEN_REPLY: Reply = (
        200,
        "text/javascript",
        r#"({"cselibVersion": "v1", "cse_token": "tok:1"});"#,
    );
    const GOOGLE_HIT: Reply = (
        200,
        "application/javascript",
        r#"google.search.cse.api1({"results":[{"unescapedUrl":"https://google.example/","titleNoFormatting":"G","contentNoFormatting":"g"}]});"#,
    );
    const PAYLOAD_429: Reply = (
        200,
        "application/javascript",
        r#"google.search.cse.api1({"error":{"code":429,"message":"Resource has been exhausted"}});"#,
    );
    const HTTP_429: Reply = (429, "text/html", "<title>Error 429</title>");
    const SORRY_403: Reply = (
        403,
        "text/html; charset=UTF-8",
        "<html><head><title>Sorry...</title></head><body>automated queries</body></html>",
    );
    const TOKEN_403: Reply = (
        403,
        "application/javascript",
        r#"google.search.cse.api1({"error":{"code":403,"message":"Unauthorized access"}});"#,
    );
    const DUCK_HIT: Reply = (
        200,
        "text/html",
        r#"<a class="result__a" href="https://duck.example/">D</a><a class="result__snippet" href="x">d</a>"#,
    );
    const DUCK_EMPTY: Reply = (
        200,
        "text/html",
        "<div class=\"no-results__message\"><h1>No results found</h1></div>",
    );
    // 휴지·인계 규칙을 재는 고정 순서 (실제 순서는 auto_asks_yandex_first_and_google_last)
    const TEST_ORDER: [SearchEngine; 4] = [
        SearchEngine::Google,
        SearchEngine::DuckDuckGo,
        SearchEngine::Yandex,
        SearchEngine::Seznam,
    ];
    // 상태 0은 무응답 정지
    const STALL: Reply = (0, "", "");
    const DUCK_BLOCK: Reply = (202, "text/html", "<script src=\"anomaly.js\"></script>");

    // 실제 페이지에서 스크립트·추적 속성을 뺀 표본
    macro_rules! page {
        ($name:literal) => {
            include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/web-search/",
                $name,
                ".html"
            ))
        };
    }
    const HTML: &str = "text/html; charset=utf-8";
    const YANDEX_HIT: Reply = (200, HTML, page!("yandex-site-en"));
    const YANDEX_CAPTCHA: Reply = (200, HTML, page!("yandex-captcha"));
    const YANDEX_NONE: Reply = (200, HTML, page!("yandex-site-none"));
    const SEZNAM_HIT: Reply = (200, HTML, page!("seznam-en"));
    const SEZNAM_NONE: Reply = (200, HTML, page!("seznam-ko-none"));
    const SEZNAM_CAPTCHA: Reply = (429, HTML, page!("seznam-refused"));

    // 경로별 고정 응답 서버와 받은 요청 기록
    struct FakeEngines {
        backends: SearchBackends,
        requests: Arc<Mutex<Vec<String>>>,
        replies: Arc<Mutex<HashMap<&'static str, Reply>>>,
        // 응답마다의 지연
        pace: Arc<Mutex<Duration>>,
    }
    impl FakeEngines {
        // Yandex·Seznam 은 기본 거부 상태
        fn start(google: Reply, duckduckgo: Reply) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let requests = Arc::new(Mutex::new(Vec::new()));
            let replies = Arc::new(Mutex::new(HashMap::from([
                ("/cse.js", TOKEN_REPLY),
                ("/cse/element/v1", google),
                ("/html/", duckduckgo),
                ("/search/site/", YANDEX_CAPTCHA),
                ("/search/", YANDEX_CAPTCHA),
                ("/seznam/", SEZNAM_CAPTCHA),
            ])));
            let pace = Arc::new(Mutex::new(Duration::ZERO));
            let (seen, served, delay) = (requests.clone(), replies.clone(), pace.clone());
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut raw = Vec::new();
                    let mut buffer = [0u8; 4096];
                    let request = loop {
                        let read = stream.read(&mut buffer).unwrap_or(0);
                        raw.extend_from_slice(&buffer[..read]);
                        let text = String::from_utf8_lossy(&raw).into_owned();
                        let expected = text.split_once("\r\n\r\n").map(|(head, body)| {
                            let length = head
                                .to_ascii_lowercase()
                                .lines()
                                .find_map(|line| {
                                    line.strip_prefix("content-length:")?.trim().parse().ok()
                                })
                                .unwrap_or(0usize);
                            body.len() >= length
                        });
                        if read == 0 || expected == Some(true) {
                            break text;
                        }
                    };
                    let target = request.split(' ').nth(1).unwrap_or_default();
                    let path = target.split('?').next().unwrap_or_default();
                    let (status, content_type, body) = served
                        .lock()
                        .unwrap()
                        .get(path)
                        .copied()
                        .unwrap_or((404, "text/plain", "no route"));
                    seen.lock().unwrap().push(request);
                    if status == 0 {
                        thread::spawn(move || {
                            thread::sleep(Duration::from_secs(10));
                            drop(stream);
                        });
                        continue;
                    }
                    let pause = *delay.lock().unwrap();
                    thread::sleep(pause);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    // 클라이언트 종료 대기 (127.0.0.1 리셋 회피)
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                    while matches!(stream.read(&mut buffer), Ok(read) if read > 0) {}
                }
            });
            let backends = SearchBackends {
                auto_order: TEST_ORDER,
                google_url: base.clone(),
                duckduckgo_url: format!("{base}/html/"),
                yandex_url: base.clone(),
                seznam_url: format!("{base}/seznam"),
                refusal_pause: REFUSAL_PAUSE,
                unreachable_pause: UNREACHABLE_PAUSE,
                pauses: Mutex::new(HashMap::new()),
                cse_tokens: Mutex::new(HashMap::new()),
            };
            Self {
                backends,
                requests,
                replies,
                pace,
            }
        }
        fn set_reply(&self, path: &'static str, reply: Reply) {
            self.replies.lock().unwrap().insert(path, reply);
        }
        // 엔진 하나의 모든 경로를 같은 응답으로
        fn set_engine(&self, engine: SearchEngine, reply: Reply) {
            let paths: &[&'static str] = match engine {
                SearchEngine::Auto => &[],
                SearchEngine::Google => &["/cse/element/v1"],
                SearchEngine::DuckDuckGo => &["/html/"],
                SearchEngine::Yandex => &["/search/site/", "/search/"],
                SearchEngine::Seznam => &["/seznam/"],
            };
            for path in paths {
                self.set_reply(path, reply);
            }
        }
        // 닫힌 포트로 돌린 엔진
        fn disconnect(&mut self, engine: SearchEngine) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let closed = format!("http://{}", listener.local_addr().unwrap());
            match engine {
                SearchEngine::Auto => {}
                SearchEngine::Google => self.backends.google_url = closed,
                SearchEngine::DuckDuckGo => self.backends.duckduckgo_url = closed,
                SearchEngine::Yandex => self.backends.yandex_url = closed,
                SearchEngine::Seznam => self.backends.seznam_url = closed,
            }
        }
        fn search(&self, engine: SearchEngine) -> Result<SearchOutcome, Vec<String>> {
            self.search_within(engine, 20_000, "rust search")
        }
        fn search_within(
            &self,
            engine: SearchEngine,
            timeout_ms: u64,
            query: &str,
        ) -> Result<SearchOutcome, Vec<String>> {
            let opts = FetchOptions {
                timeout_ms,
                ..FetchOptions::default()
            };
            let request = SearchRequest {
                query,
                count: 5,
                lang: "en",
                opts: &opts,
                deadline: Instant::now().checked_add(Duration::from_millis(timeout_ms)),
            };
            run_search(&self.backends, engine, request)
        }
        // 요청 경로 꺼내기
        fn take_paths(&self) -> Vec<String> {
            std::mem::take(&mut *self.requests.lock().unwrap())
                .iter()
                .map(|request| {
                    let target = request.split(' ').nth(1).unwrap_or_default();
                    target.split('?').next().unwrap_or_default().to_string()
                })
                .collect()
        }
    }

    #[test]
    fn parses_engine_names() {
        assert_eq!(parse_engine("").unwrap(), SearchEngine::Auto);
        assert_eq!(parse_engine("Google").unwrap(), SearchEngine::Google);
        assert_eq!(
            parse_engine("duckduckgo").unwrap(),
            SearchEngine::DuckDuckGo
        );
        assert_eq!(parse_engine("Yandex").unwrap(), SearchEngine::Yandex);
        assert_eq!(parse_engine("seznam").unwrap(), SearchEngine::Seznam);
        for refused in ["ddg", "naver", "bing"] {
            assert!(parse_engine(refused).is_err(), "{refused}");
        }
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
        assert_eq!(error.kind, FailureKind::OutOfTime);
        assert!(error.reason.contains("budget"), "{error:?}");
    }

    #[test]
    fn google_throttle_falls_through_at_once_and_pauses_auto() {
        for throttle in [PAYLOAD_429, HTTP_429, SORRY_403] {
            let engines = FakeEngines::start(throttle, DUCK_HIT);

            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(outcome.engine, "DuckDuckGo");
            assert_eq!(outcome.hits[0].url, "https://duck.example/");
            let paths = engines.take_paths();
            assert_eq!(
                paths,
                ["/cse.js", "/cse/element/v1", "/html/"],
                "{throttle:?}"
            );

            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(engines.take_paths(), ["/html/"], "{throttle:?}");
            assert!(
                outcome.failures[0].starts_with("Google: skipped for "),
                "{:?}",
                outcome.failures
            );

            let failures = engines.search(SearchEngine::Google).unwrap_err();
            assert_eq!(engines.take_paths(), ["/cse.js", "/cse/element/v1"]);
            assert_eq!(failures.len(), 1, "{failures:?}");
        }
    }
    #[test]
    fn throttled_token_script_pauses_google_too() {
        for throttle in [HTTP_429, SORRY_403] {
            let engines = FakeEngines::start(GOOGLE_HIT, DUCK_HIT);
            engines.set_reply("/cse.js", throttle);
            for expected in [&["/cse.js", "/html/"][..], &["/html/"][..]] {
                let outcome = engines.search(SearchEngine::Auto).unwrap();
                assert_eq!(outcome.engine, "DuckDuckGo");
                assert_eq!(engines.take_paths(), expected, "{throttle:?}");
            }
        }
    }
    #[test]
    fn google_pause_ends_after_its_time() {
        let mut engines = FakeEngines::start(SORRY_403, DUCK_HIT);
        engines.backends.refusal_pause = Duration::from_millis(400);
        engines.search(SearchEngine::Auto).unwrap();
        engines.set_reply("/cse/element/v1", GOOGLE_HIT);

        thread::sleep(Duration::from_millis(450));
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "Google");
        assert!(outcome.failures.is_empty(), "{:?}", outcome.failures);
    }
    #[test]
    fn named_google_success_ends_the_pause() {
        let engines = FakeEngines::start(HTTP_429, DUCK_HIT);
        engines.search(SearchEngine::Auto).unwrap();
        engines.set_reply("/cse/element/v1", GOOGLE_HIT);

        assert_eq!(
            engines.search(SearchEngine::Google).unwrap().engine,
            "Google"
        );
        assert_eq!(engines.search(SearchEngine::Auto).unwrap().engine, "Google");
    }
    #[test]
    fn google_failing_on_every_id_is_paused() {
        let no_token: Reply = (200, "text/javascript", "({})");
        let gone: Reply = (410, "text/html", "<title>Gone</title>");
        let garbled: Reply = (200, "text/html", "<title>moved</title>");
        for (path, reply) in [
            ("/cse/element/v1", TOKEN_403),
            ("/cse/element/v1", gone),
            ("/cse.js", (400, "text/html", "<title>Bad id</title>")),
            ("/cse/element/v1", garbled),
            ("/cse.js", gone),
            ("/cse.js", no_token),
        ] {
            let engines = FakeEngines::start(GOOGLE_HIT, DUCK_HIT);
            engines.set_reply(path, reply);
            let count_tries = || {
                let paths = engines.take_paths();
                paths.iter().filter(|asked| *asked == path).count()
            };
            assert_eq!(
                engines.search(SearchEngine::Auto).unwrap().engine,
                "DuckDuckGo"
            );
            assert_eq!(count_tries(), GOOGLE_CSE_IDS.len() * 2, "{reply:?}");

            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(engines.take_paths(), ["/html/"], "{reply:?}");
            let note = &outcome.failures[0];
            assert!(note.starts_with("Google: skipped for "), "{note}");

            // 이름으로 부르면 시도하고, 답하면 휴지 끝
            engines.search(SearchEngine::Google).unwrap_err();
            assert_eq!(count_tries(), GOOGLE_CSE_IDS.len() * 2, "{reply:?}");
            engines.set_reply("/cse.js", TOKEN_REPLY);
            engines.set_reply("/cse/element/v1", GOOGLE_HIT);
            engines.search(SearchEngine::Google).unwrap();
            assert_eq!(engines.search(SearchEngine::Auto).unwrap().engine, "Google");
        }
    }
    #[test]
    fn query_every_id_turns_down_leaves_google_awake() {
        let status_400: Reply = (400, "application/json", r#"{"error":{"code":400}}"#);
        let payload_400: Reply = (
            200,
            "application/javascript",
            r#"google.search.cse.api1({"error":{"code":400,"message":"Invalid argument"}});"#,
        );
        for reply in [status_400, payload_400] {
            let engines = FakeEngines::start(reply, DUCK_HIT);
            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(outcome.engine, "DuckDuckGo");
            assert!(outcome.failures[0].contains("400"), "{outcome:?}");

            engines.set_reply("/cse/element/v1", GOOGLE_HIT);
            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(outcome.engine, "Google", "{outcome:?}");
        }
    }
    #[test]
    fn slow_failing_google_is_paused_before_every_id_was_tried() {
        let gone: Reply = (410, "text/html", "<title>Gone</title>");
        let engines = FakeEngines::start(gone, DUCK_HIT);
        *engines.pace.lock().unwrap() = Duration::from_millis(200);
        let search = || engines.search_within(SearchEngine::Auto, 8_000, "rust search");
        assert_eq!(search().unwrap().engine, "DuckDuckGo");
        engines.take_paths();
        let note = search().unwrap().failures.remove(0);
        assert_eq!(engines.take_paths(), ["/html/"]);
        assert!(note.contains("HTTP 410"), "{note}");
    }
    #[test]
    fn empty_or_cancelled_google_is_not_paused() {
        let empty: Reply = (
            200,
            "application/javascript",
            r#"google.search.cse.api1({"cursor":{},"results":[]});"#,
        );
        let engines = FakeEngines::start(empty, DUCK_HIT);
        for _ in 0..2 {
            engines.search(SearchEngine::Auto).unwrap();
            let paths = engines.take_paths();
            assert!(paths.contains(&"/cse/element/v1".to_string()), "{paths:?}");
        }

        engines.set_engine(SearchEngine::Google, GOOGLE_HIT);
        let scope = enter_cancel_scope(Some(Arc::new(AtomicBool::new(true))));
        engines.search(SearchEngine::Google).unwrap_err();
        drop(scope);
        assert_eq!(engines.search(SearchEngine::Auto).unwrap().engine, "Google");
    }
    #[test]
    fn unresolved_host_counts_as_unreachable() {
        let reason = resolve_and_check("http://no-such-host.invalid/", false)
            .err()
            .unwrap();
        assert_eq!(EngineFailure::from(reason).kind, FailureKind::Unreachable);
    }
    #[test]
    fn google_requests_carry_one_chrome_version() {
        let engines = FakeEngines::start(GOOGLE_HIT, DUCK_HIT);
        engines.search(SearchEngine::Google).unwrap();
        let requests = engines.requests.lock().unwrap();
        assert_eq!(requests.len(), 2, "{requests:?}");
        for request in requests.iter() {
            let head = request.to_ascii_lowercase();
            let (_, agent) = head.split_once(" chrome/").unwrap();
            let major = agent.split('.').next().unwrap();
            let brand = format!("\"google chrome\";v=\"{major}\"");
            assert!(head.contains(&brand), "{head}");
        }
    }
    #[test]
    fn stalled_engine_leaves_time_for_the_next() {
        let engines = FakeEngines::start(STALL, DUCK_HIT);
        let outcome = engines
            .search_within(SearchEngine::Auto, 3_000, "rust search")
            .unwrap();
        assert_eq!(outcome.engine, "DuckDuckGo");
        assert_eq!(outcome.failures.len(), 1, "{:?}", outcome.failures);
        assert_eq!(
            engines.take_paths(),
            ["/cse.js", "/cse/element/v1", "/html/"]
        );
    }
    #[test]
    fn named_engine_keeps_the_whole_time() {
        let engines = FakeEngines::start(STALL, DUCK_HIT);
        let started = Instant::now();
        let failures = engines
            .search_within(SearchEngine::Google, 1_600, "rust search")
            .unwrap_err();
        assert!(started.elapsed() > Duration::from_millis(1_300));
        assert_eq!(engines.take_paths(), ["/cse.js", "/cse/element/v1"]);
        assert!(
            failures[0].contains("could not establish a connection"),
            "{failures:?}"
        );
    }
    #[test]
    fn auto_names_why_every_engine_refused() {
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        let failures = engines.search(SearchEngine::Auto).unwrap_err();
        assert_eq!(failures.len(), TEST_ORDER.len(), "{failures:?}");
        for (failure, expected) in failures.iter().zip([
            "Google: element search returned HTTP 403 (block page)",
            "DuckDuckGo: HTTP 202 with a bot challenge",
            "Yandex: site search: HTTP 200 with a captcha page; main search: HTTP 200 with a captcha page",
            "Seznam: HTTP 429 with a captcha page",
        ]) {
            assert!(failure.starts_with(expected), "{failure}");
        }

        // 거부한 엔진은 쉬고 사유는 그대로 남음
        engines.take_paths();
        let failures = engines.search(SearchEngine::Auto).unwrap_err();
        assert_eq!(engines.take_paths(), ["/seznam/"]);
        assert_eq!(failures.len(), TEST_ORDER.len(), "{failures:?}");
        assert!(failures[0].contains("s more after: element search returned HTTP 403"));
        assert!(failures[2].contains("captcha page"), "{failures:?}");
    }
    #[test]
    fn any_failing_engine_hands_over_within_the_time() {
        let hits = [GOOGLE_HIT, DUCK_HIT, YANDEX_HIT, SEZNAM_HIT];
        let timeout_ms = 6_000;
        for failure in ["refused", "stalled", "unreachable"] {
            for (failing, next) in TEST_ORDER.into_iter().enumerate().skip(1) {
                let mut engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
                for (engine, hit) in TEST_ORDER.into_iter().zip(hits).skip(failing) {
                    engines.set_engine(engine, hit);
                }
                for engine in TEST_ORDER.into_iter().take(failing) {
                    match failure {
                        "stalled" => engines.set_engine(engine, STALL),
                        "unreachable" => engines.disconnect(engine),
                        _ => {}
                    }
                }

                let started = Instant::now();
                let outcome = engines
                    .search_within(SearchEngine::Auto, timeout_ms, "rust search")
                    .unwrap();
                let elapsed = started.elapsed();
                assert_eq!(
                    outcome.engine,
                    next.label(),
                    "{failure}: {:?}",
                    outcome.failures
                );
                assert_eq!(outcome.failures.len(), failing, "{:?}", outcome.failures);
                assert!(
                    elapsed < Duration::from_millis(timeout_ms),
                    "{failure} {failing}: {elapsed:?}"
                );
            }
        }
    }
    #[test]
    fn unreachable_engine_waits_behind_the_others() {
        let mut engines = FakeEngines::start(GOOGLE_HIT, DUCK_HIT);
        engines.set_engine(SearchEngine::Yandex, YANDEX_HIT);
        let google_url = engines.backends.google_url.clone();
        engines.disconnect(SearchEngine::Google);
        engines.search(SearchEngine::Auto).unwrap();

        // 휴지 중에는 접속 시도 없이 다음 엔진부터
        let started = Instant::now();
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "DuckDuckGo");
        assert!(started.elapsed() < Duration::from_millis(1_000));
        assert!(
            outcome.failures[0].starts_with("Google: skipped for "),
            "{:?}",
            outcome.failures
        );

        // 나머지가 모두 실패하면 휴지 중인 엔진도 시도
        engines.backends.google_url = google_url;
        engines.set_engine(SearchEngine::DuckDuckGo, DUCK_BLOCK);
        engines.set_engine(SearchEngine::Yandex, YANDEX_CAPTCHA);
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "Google", "{:?}", outcome.failures);
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "Google");
        assert!(
            !outcome.failures.iter().any(|note| note.contains("Google")),
            "{:?}",
            outcome.failures
        );
    }
    #[test]
    fn dropped_connection_counts_as_unreachable() {
        let detail = format!("{HOST_DROPPED} 5 s ago; not tried again for 595 s");
        let reason = classify_detail(DUCKDUCKGO_URL, &detail, true);
        assert!(!reason.contains(CONNECT_FAILED), "{reason}");
        assert_eq!(EngineFailure::from(reason).kind, FailureKind::Unreachable);
    }
    #[test]
    fn engines_blocked_together_cost_one_connect_limit() {
        // 공개 주소로 통과하지만 답이 오지 않는 측정용 대역 (RFC 2544)
        let mut engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        engines.set_engine(SearchEngine::Seznam, SEZNAM_HIT);
        engines.backends.duckduckgo_url = "http://198.18.0.1/html/".to_string();
        engines.backends.yandex_url = "http://198.18.0.2".to_string();
        let started = Instant::now();
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(outcome.engine, "Seznam", "{:?}", outcome.failures);
        for failure in &outcome.failures[1..] {
            assert!(failure.contains(HOST_DROPPED), "{failure}");
        }
        assert!(elapsed < Duration::from_millis(4_500), "{elapsed:?}");
    }
    #[test]
    fn cancelled_search_leaves_a_waiting_scout() {
        let (_sender, scout) = mpsc::channel();
        let _scope = enter_cancel_scope(Some(Arc::new(AtomicBool::new(true))));
        let started = Instant::now();
        let deadline = Instant::now() + Duration::from_secs(5);
        await_scout(&scout, Some(deadline));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
    #[test]
    fn hurried_timeout_does_not_rest_the_engine() {
        let engines = FakeEngines::start(STALL, DUCK_HIT);
        let _ = engines.search_within(SearchEngine::Auto, 400, "rust search");
        engines.set_engine(SearchEngine::Google, GOOGLE_HIT);
        engines.take_paths();
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "Google");
        assert!(!engines.take_paths().contains(&"/html/".to_string()));
    }
    #[test]
    fn unreachable_does_not_shorten_a_refusal() {
        let mut engines = FakeEngines::start(SORRY_403, DUCK_HIT);
        engines.search(SearchEngine::Auto).unwrap();
        engines.disconnect(SearchEngine::Google);
        engines.search(SearchEngine::Google).unwrap_err();
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert!(
            outcome.failures[0].contains("HTTP 403"),
            "{:?}",
            outcome.failures
        );
    }
    // 2. 연결하지 못한 엔진 ---------------------------------------------------
    #[test]
    fn unreachable_engines_come_from_this_search_and_the_rest_memory() {
        // 1. 기록 없음
        let mut engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        engines.disconnect(SearchEngine::DuckDuckGo);
        assert!(list_unreachable(&engines.backends, SearchEngine::Google, &[]).is_empty());

        // 2. 이번 검색의 사유 (거부한 엔진은 제외)
        let failures = engines.search(SearchEngine::Auto).unwrap_err();
        let listed = list_unreachable(&engines.backends, SearchEngine::Auto, &failures);
        assert_eq!(listed, ["DuckDuckGo"]);

        // 3. 다음 호출의 휴지 기록
        let listed = list_unreachable(&engines.backends, SearchEngine::Google, &[]);
        assert_eq!(listed, ["DuckDuckGo"]);
        assert!(list_unreachable(&engines.backends, SearchEngine::DuckDuckGo, &[]).is_empty());
    }
    #[test]
    fn no_results_needs_an_engine_that_said_so() {
        // 거부만 있으면 오류, 하나라도 없음이라 답하면 거부 사유와 함께 없음
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        engines.set_engine(SearchEngine::Yandex, YANDEX_NONE);
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert!(outcome.hits.is_empty());
        assert_eq!(outcome.engine, "Yandex");
        assert_eq!(outcome.failures.len(), 3, "{:?}", outcome.failures);

        let engines = FakeEngines::start(SORRY_403, DUCK_EMPTY);
        engines.set_engine(SearchEngine::Yandex, YANDEX_HIT);
        let outcome = engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(outcome.engine, "Yandex");
        assert_eq!(outcome.failures[1], "DuckDuckGo: no results");
    }
    #[test]
    fn unrecognized_page_is_not_zero_results() {
        let engines = FakeEngines::start(SORRY_403, DUCK_EMPTY);
        let outcome = engines.search(SearchEngine::DuckDuckGo).unwrap();
        assert!(outcome.hits.is_empty());

        for body in [
            "<form action=\"https://consent.example/save\">Before you continue</form>",
            "<article class=\"hit\"><a href=\"https://a.example/\">A</a></article>",
        ] {
            let engines = FakeEngines::start(SORRY_403, DUCK_EMPTY);
            for engine in [
                SearchEngine::DuckDuckGo,
                SearchEngine::Yandex,
                SearchEngine::Seznam,
            ] {
                engines.set_engine(engine, (200, "text/html", body));
                let failures = engines.search(engine).unwrap_err();
                assert!(failures[0].contains("unrecognized page"), "{failures:?}");
            }
        }
    }
    #[test]
    fn parses_real_yandex_pages() {
        for (page, count, first_url, first_title) in [
            (
                page!("yandex-site-en"),
                3,
                "https://docs.rs/ureq/latest/ureq/",
                "ureq - Rust | A simple, safe HTTP client.",
            ),
            (
                page!("yandex-site-ko"),
                3,
                "https://www.youtube.com/watch?v=JgtEl0uwzqA",
                "율곡선생 76기 20강 Spring boot 스프링 부트 AOP를 이용하여 트랜잭션...",
            ),
            (
                page!("yandex-main-en"),
                2,
                "https://docs.rs/ureq/latest/ureq/",
                "ureq - Rust | A simple, safe HTTP client.",
            ),
            (
                page!("yandex-main-ko"),
                3,
                "https://www.youtube.com/watch?v=JgtEl0uwzqA",
                "율곡선생 76기 20강 Spring boot 스프링 부트 AOP를 이용하여...",
            ),
            (
                page!("yandex-main-operator"),
                3,
                "https://github.com/code-yeongyu/ast-grep-skill",
                "GitHub - code-yeongyu/ast-grep-skill: LLM-neutral skill for...",
            ),
        ] {
            let hits = parse_yandex(page, 10);
            assert_eq!(hits.len(), count, "{hits:?}");
            assert_eq!(hits[0].url, first_url);
            assert_eq!(hits[0].title, first_title);
            for hit in &hits {
                assert!(!hit.title.is_empty() && !hit.snippet.is_empty(), "{hit:?}");
                assert!(!hit.snippet.contains('<'), "{hit:?}");
            }
            assert_eq!(parse_yandex(page, 1).len(), 1);
        }
        let hits = parse_yandex(page!("yandex-site-operator"), 10);
        assert_eq!(hits.len(), 4, "{hits:?}");
        for hit in &hits {
            assert!(hit.url.starts_with("https://www.reddit.com/"), "{hit:?}");
        }
        for page in [page!("yandex-site-none"), page!("yandex-captcha")] {
            assert!(parse_yandex(page, 10).is_empty());
        }
    }
    #[test]
    fn parses_real_seznam_pages() {
        let hits = parse_seznam(page!("seznam-en"), 10);
        assert_eq!(hits.len(), 3, "{hits:?}");
        assert_eq!(hits[1].url, "https://github.com/algesten/ureq");
        assert_eq!(
            hits[1].title,
            "GitHub - algesten/ureq: A simple, safe HTTP client · GitHub"
        );
        assert!(
            hits[1].snippet.starts_with("A simple, safe HTTP client."),
            "{:?}",
            hits[1]
        );
        assert_eq!(parse_seznam(page!("seznam-en"), 1).len(), 1);
        let hits = parse_seznam(page!("seznam-operator"), 10);
        assert_eq!(hits.len(), 3, "{hits:?}");
        for hit in &hits {
            assert!(hit.url.starts_with("https://github.com/"), "{hit:?}");
        }
        assert!(parse_seznam(page!("seznam-ko-none"), 10).is_empty());
        assert!(parse_seznam(page!("seznam-refused"), 10).is_empty());
    }
    #[test]
    fn new_engines_tell_empty_from_refused() {
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        for (engine, none, captcha) in [
            (SearchEngine::Yandex, YANDEX_NONE, YANDEX_CAPTCHA),
            (SearchEngine::Seznam, SEZNAM_NONE, SEZNAM_CAPTCHA),
        ] {
            engines.set_engine(engine, none);
            assert!(engines.search(engine).unwrap().hits.is_empty());
            engines.set_engine(engine, captcha);
            let failures = engines.search(engine).unwrap_err();
            assert!(failures[0].contains("captcha page"), "{failures:?}");
        }

        // 없음 표식이 섞인 차단 페이지도 거부
        let body = "<script src=\"anomaly.js\"></script><p class=\"no-results\"></p>";
        engines.set_engine(SearchEngine::DuckDuckGo, (200, "text/html", body));
        let failures = engines.search(SearchEngine::DuckDuckGo).unwrap_err();
        assert!(failures[0].contains("bot challenge"), "{failures:?}");
    }
    #[test]
    fn yandex_moves_past_unknown_boxes_and_captchas() {
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        let unknown_id: Reply = (200, HTML, page!("yandex-site-unknown-id"));
        engines.set_reply("/search/", (200, HTML, page!("yandex-main-ko")));
        for (reply, box_requests) in [(unknown_id, SITE_SEARCH_IDS.len()), (YANDEX_CAPTCHA, 1)] {
            engines.set_reply("/search/site/", reply);
            let outcome = engines.search(SearchEngine::Yandex).unwrap();
            assert!(!outcome.hits.is_empty());
            let paths = engines.take_paths();
            assert_eq!(paths.len(), box_requests + 1, "{paths:?}");
            assert_eq!(paths.last().unwrap(), "/search/");
        }
    }
    #[test]
    fn parallel_searches_all_reach_the_working_engine() {
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        engines.set_engine(SearchEngine::Yandex, YANDEX_HIT);
        thread::scope(|scope| {
            let searches: Vec<_> = (0..6)
                .map(|_| scope.spawn(|| engines.search(SearchEngine::Auto)))
                .collect();
            for search in searches {
                let outcome = search.join().unwrap().unwrap();
                assert_eq!(outcome.engine, "Yandex", "{:?}", outcome.failures);
            }
        });
        engines.take_paths();
        engines.search(SearchEngine::Auto).unwrap();
        assert_eq!(engines.take_paths(), ["/search/site/"]);
    }
    #[test]
    fn auto_spares_seznam_for_korean() {
        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        let failures = engines
            .search_within(SearchEngine::Auto, 20_000, "스프링 부트")
            .unwrap_err();
        assert!(!engines.take_paths().contains(&"/seznam/".to_string()));
        assert!(failures.iter().any(|note| note.starts_with("Seznam: ")));
    }

    // 3. 엔진 순서와 검색어 -----------------------------------------------------
    #[test]
    fn auto_asks_yandex_first_and_google_last() {
        let mut engines = FakeEngines::start(GOOGLE_HIT, DUCK_HIT);
        engines.backends.auto_order = AUTO_ORDER;
        engines.set_engine(SearchEngine::Yandex, YANDEX_HIT);
        engines.set_engine(SearchEngine::Seznam, SEZNAM_HIT);

        for (expected, refusal) in [
            ("Yandex", YANDEX_CAPTCHA),
            ("DuckDuckGo", DUCK_BLOCK),
            ("Seznam", SEZNAM_CAPTCHA),
            ("Google", SORRY_403),
        ] {
            let outcome = engines.search(SearchEngine::Auto).unwrap();
            assert_eq!(outcome.engine, expected, "{:?}", outcome.failures);
            let paths = engines.take_paths();
            let has_google = paths.iter().any(|path| path.starts_with("/cse"));
            assert_eq!(has_google, expected == "Google", "{paths:?}");
            engines.set_engine(parse_engine(expected).unwrap(), refusal);
        }
        engines.search(SearchEngine::Auto).unwrap_err();
    }
    #[test]
    fn yandex_gets_its_own_or_operator() {
        for (query, expected) in [
            ("a site:x.com OR site:y.com", "a site:x.com | site:y.com"),
            ("a OR b OR c", "a | b | c"),
            ("\"this OR that\" OR b", "\"this OR that\" | b"),
            ("ORM or order", "ORM or order"),
            ("러스트 비동기", "러스트 비동기"),
        ] {
            assert_eq!(translate_or(query), expected);
        }

        let engines = FakeEngines::start(SORRY_403, DUCK_BLOCK);
        engines.set_engine(SearchEngine::Yandex, YANDEX_HIT);
        engines
            .search_within(SearchEngine::Yandex, 20_000, "a OR b")
            .unwrap();
        let requests = engines.requests.lock().unwrap();
        assert!(requests[0].contains("text=a%20%7C%20b "), "{requests:?}");
    }
}

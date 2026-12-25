//! fallback.rs
//! core::web::fallback
//!
//! Site-independent ways to read a page whose first answer was a block, tried in order of cost:
//! a second coherent client identity, a script check answered offline in an installed browser,
//! the live page in that browser, and a Wayback Machine snapshot that starts while the browser is
//! still working. Each result says which way it came from, and a snapshot carries its date.
//! The browser runs only with [web] browser = true, and a URL that carries a secret is never sent to
//! the archive. A step that worked is remembered per host and a refusal per page, for a few minutes
//! (host_memory).
//! finish_page completes a page that was not blocked but whose text only its scripts bring.
//!

use super::browser::{BrowserPlan, answer_check, find_browser, render_page};
use super::challenge::{CAPTCHA_PAGE, LOGIN_WALL, SCRIPT_CHECK, mark_login_wall};
use super::dial::{enter_redial_scope, is_redial_scope};
use super::host_memory::{Refusal, Step, clear_refusals, host_key, recall};
use super::host_memory::{note_missing, note_refusal, note_success, note_unclear};
use super::html::html_to_text;
use super::http::{FetchOptions, FetchedPage, http_fetch, parse_url, resolve_url};
use crate::core::cancel::{current_cancel_flag, enter_cancel_scope};
use crate::core::settings::{WebSettings, settings};
use regex::Regex;
use std::net::{IpAddr, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, LazyLock};
use std::thread;
use std::time::{Duration, Instant};

// Chrome 형태를 거부하는 사이트용 두 번째 신원 (wreq는 TLS·헤더까지 Safari로 일치)
pub(super) const SECOND_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.4 Safari/605.1.15";
const ARCHIVE_ROOT: &str = "https://web.archive.org";
// 브라우저가 이 시간 안에 읽으면 아카이브로는 요청하지 않음
const ARCHIVE_HEAD_START: Duration = Duration::from_secs(6);
// 브라우저 종료 뒤 결과 정리 몫
const CLOSING_RESERVE: Duration = Duration::from_millis(500);
const MIN_BROWSER_TIME: Duration = Duration::from_secs(3);
// 사이트 거부로 보는 최소 대기
const FULL_BROWSER_TRIAL: Duration = Duration::from_secs(12);
const MAX_SCRIPT_HOPS: usize = 4;
const READABLE_TEXT: usize = 200;
// 주소 안에 겹쳐 인코딩된 주소의 확인 한도
const MAX_ENCODING_DEPTH: usize = 6;
// 글이 거의 없는데도 이 크기를 넘으면 스크립트가 채우는 문서로 봄
const SHELL_BYTES: usize = 20 * 1024;
static SCRIPT_MOVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)\blocation\.(?:replace|assign)\(\s*(?:&quot;|&#3[49];|["'])([^"'<>\s]{1,2048}?)(?:&quot;|&#3[49];|["'])\s*\)"#).unwrap()
});
static META_MOVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)<meta\b[^>]*http-equiv=["']?refresh["']?[^>]*content=["']\s*\d+\s*;\s*url=['"]?([^"'>\s]+)"#,
    )
    .unwrap()
});

// Wayback으로 보내지 않을 query 키 (이름 기준, 대소문자 무시): 전체 일치 / 부분 일치
const SECRET_QUERY_KEYS: [&str; 9] = [
    "sid", "code", "otp", "sig", "key", "pass", "pwd", "state", "auth",
];
const SECRET_QUERY_PARTS: [&str; 12] = [
    "token",
    "secret",
    "password",
    "session",
    "signature",
    "credential",
    "apikey",
    "api_key",
    "access_key",
    "x-amz-",
    "x-goog-",
    "jwt",
];

#[derive(Clone, Debug)]
pub struct AlternatePage {
    pub page: FetchedPage,
    pub via: String,
    pub source_url: String,
}

// 1. Fallback entry -----------------------------------------------------------
// 실패 사유는 한 줄씩 모아 호출자가 원 응답 에러에 덧붙인다.
// 대체 요청 전체가 opts.timeout_ms 하나를 나눠 쓰고, 사유를 전할 몫은 남긴다.
// - loopback은 어떤 대체 경로도, 비밀값이 실린 URL은 아카이브를 쓰지 않음
pub fn fetch_alternate(
    url: &str,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<AlternatePage, Vec<String>> {
    // DNS 확인 시간도 포함
    let reserve = CLOSING_RESERVE.as_millis() as u64;
    let budget = Budget::start(opts.timeout_ms - reserve.min(opts.timeout_ms / 10));

    // 1) 대상 정리: fragment 제거, authority·host 추출
    let target = url.trim();
    let target = target.split('#').next().unwrap_or(target);
    let authority = target.split_once("://").map_or("", |(_, rest)| {
        rest.split(['/', '?']).next().unwrap_or(rest)
    });
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match host.strip_prefix('[') {
        Some(bracketed) => bracketed.split(']').next().unwrap_or(bracketed),
        None => host.split(':').next().unwrap_or(host),
    };

    // 2) 로컬 URL을 외부 서비스로 보내지 않음
    if host.is_empty() || resolves_loopback(host) {
        return Err(vec![
            "fallback skipped: loopback or unresolvable host has no public alternate source"
                .to_string(),
        ]);
    }

    // 3) 단계 실행
    let ladder = Ladder {
        opts,
        allow_private,
        browser: installed_browser(&settings().web),
        archive_root: ARCHIVE_ROOT,
        archive_head_start: ARCHIVE_HEAD_START,
    };
    let key = host_key(target).unwrap_or_else(|| host.to_string());
    ladder.climb(target, &key, &budget)
}
// 정상 응답이지만 글이 없는 껍데기(스크립트 이동, 스크립트가 그리는 문서)의 완성본.
// 이미 읽을 수 있거나 완성하지 못하면 None, 호출자는 원 응답을 그대로 쓴다.
pub fn finish_page(
    origin: &FetchedPage,
    opts: &FetchOptions,
    allow_private: bool,
) -> Option<AlternatePage> {
    if !is_script_shell(origin) {
        return None;
    }
    let host = parse_url(&origin.final_url).ok()?.host;
    if resolves_loopback(&host) {
        return None;
    }
    let ladder = Ladder {
        opts,
        allow_private,
        browser: installed_browser(&settings().web),
        archive_root: ARCHIVE_ROOT,
        archive_head_start: ARCHIVE_HEAD_START,
    };
    ladder.finish(
        origin,
        &host_key(&origin.final_url)?,
        &Budget::start(opts.timeout_ms),
    )
}
// 해석 실패도 확인 불가로 보고 loopback 취급
fn resolves_loopback(host: &str) -> bool {
    match (host, 80).to_socket_addrs() {
        Ok(mut addrs) => addrs.any(|addr| match addr.ip() {
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
            ip => ip.is_loopback(),
        }),
        Err(_) => true,
    }
}
fn installed_browser(web: &WebSettings) -> Result<PathBuf, String> {
    if !web.browser {
        return Err("off; browser = true under [web] in the config file lets an installed Chrome, Chromium, Brave, or Vivaldi open such pages".to_string());
    }
    if web.proxy.is_some() {
        return Err(
            "skipped because [web] proxy is set and the browser would bypass it".to_string(),
        );
    }
    find_browser().ok_or_else(|| "no installed Chromium-based browser was found".to_string())
}

// 2. Time and cancel budget ---------------------------------------------------
#[derive(Clone)]
pub(super) struct Budget {
    deadline: Instant,
    cancel: Option<Arc<AtomicBool>>,
}
impl Budget {
    pub(super) fn start(timeout_ms: u64) -> Self {
        let now = Instant::now();
        let longest = Duration::from_secs(24 * 3600);
        Self {
            deadline: now + Duration::from_millis(timeout_ms).min(longest),
            cancel: current_cancel_flag(),
        }
    }
    pub(super) fn capped(&self, limit: Duration) -> Self {
        Self {
            deadline: self.deadline.min(Instant::now() + limit),
            cancel: self.cancel.clone(),
        }
    }
    pub(super) fn remaining(&self) -> Result<Duration, String> {
        if self.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("time limit reached".to_string());
        }
        Ok(left)
    }
    fn is_cancelled(&self) -> bool {
        let cancelled = self.cancel.as_ref();
        cancelled.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
}

// 3. Ladder -------------------------------------------------------------------
struct Ladder<'a> {
    opts: &'a FetchOptions,
    allow_private: bool,
    // 쓸 수 없으면 그 이유
    browser: Result<PathBuf, String>,
    archive_root: &'static str,
    archive_head_start: Duration,
}
impl Ladder<'_> {
    fn climb(
        &self,
        target: &str,
        key: &str,
        budget: &Budget,
    ) -> Result<AlternatePage, Vec<String>> {
        // 1) 지난 결과가 정하는 순서와 생략
        let learned = recall(key, target);
        let mut steps = [Step::SecondIdentity, Step::Browser];
        if learned.first_step == Some(Step::Browser) {
            steps.reverse();
        }
        let refusal = learned
            .page_refusal
            .or(learned.host_refusal)
            .filter(|refusal| !refusal.is_retried_by(self.opts.timeout_ms));
        if let Some(refusal) = &refusal
            && let Some(reason) = refusal.missing_reason()
        {
            let mut failures = refusal.describe();
            failures.push(format!("Wayback Machine: {reason}"));
            return Err(failures);
        }

        // 2) 거부가 기억되면 아카이브 먼저
        let mut archive = None;
        if refusal.is_some() {
            let half = budget.remaining().unwrap_or_default() / 2;
            let early = budget.capped(half.min(self.archive_head_start));
            let mut run = self.start_archive(target, budget);
            let outcome = run.as_mut().ok().map(|run| run.finish(&early));
            match outcome {
                Some(Ok(found)) => return Ok(found),
                Some(Err(miss)) if early.remaining().is_ok() => archive = Some(Err(miss)),
                // 아직 찾는 중이면 아래 단계와 병행
                Some(Err(_)) | None => archive = Some(run),
            }
        }

        // 3) 사이트에 묻는 단계와 병행 아카이브
        let mut trail = Trail::default();
        for step in steps {
            let outcome = match step {
                Step::SecondIdentity => self.read_as_second_identity(target, budget),
                Step::Browser => {
                    archive.get_or_insert_with(|| self.start_archive(target, budget));
                    self.read_in_browser(target, trail.saw_captcha, budget)
                }
            };
            if let Some(found) = trail.weigh(step, outcome) {
                note_success(key, step);
                return Ok(found);
            }
        }
        if trail.is_refusal() && !budget.is_cancelled() {
            note_refusal(key, trail.to_refusal(target, self.opts.timeout_ms));
        } else {
            note_unclear(key, target, trail.browser == Verdict::Unclear);
        }

        // 4) 아카이브 스냅샷
        let archive = archive.unwrap_or_else(|| Err(Miss::from("not asked".to_string())));
        match archive.and_then(|mut run| run.finish(budget)) {
            Ok(found) => return Ok(found),
            Err(miss) => {
                if !budget.is_cancelled() {
                    note_missing(key, target, &miss.reason);
                }
                trail
                    .failures
                    .push(format!("Wayback Machine: {}", miss.reason));
            }
        }
        let thin = trail.thin.filter(|found| !is_script_shell(&found.page));
        thin.ok_or(trail.failures)
    }
    // 원 응답과 같은 신원으로 이동을 따라가고, 그래도 글이 없으면 브라우저
    fn finish(&self, origin: &FetchedPage, key: &str, budget: &Budget) -> Option<AlternatePage> {
        let page_refusal = recall(key, &origin.final_url).page_refusal;
        if page_refusal.is_some_and(|refusal| !refusal.is_retried_by(self.opts.timeout_ms)) {
            return None;
        }
        let agent = &self.opts.user_agent;
        let moved = self.follow_scripts(origin.clone(), agent, budget);
        if let Ok((page, _)) = moved {
            if is_readable(&page) {
                return Some(AlternatePage {
                    source_url: page.final_url.clone(),
                    page,
                    via: "the address its script moves to".to_string(),
                });
            }
            if page.challenge.is_some() {
                let found = self.climb(&origin.final_url, key, budget).ok();
                return found.filter(|found| is_readable(&found.page));
            }
        }
        let mut trail = Trail::default();
        let live = self.read_in_browser(&origin.final_url, false, budget);
        let found = trail.weigh(Step::Browser, live);
        if found.is_some() {
            clear_refusals(key);
        } else if trail.is_refusal() && !budget.is_cancelled() {
            note_refusal(
                key,
                trail.to_refusal(&origin.final_url, self.opts.timeout_ms),
            );
        }
        found
    }
    fn request(&self, url: &str, agent: &str, budget: &Budget) -> Result<FetchedPage, String> {
        let left = budget.remaining()?;
        let options = FetchOptions {
            timeout_ms: (left.as_millis() as u64).max(1),
            user_agent: agent.to_string(),
            ..self.opts.clone()
        };
        http_fetch(url, &options, self.allow_private)
    }
    fn read_as_second_identity(
        &self,
        target: &str,
        budget: &Budget,
    ) -> Result<AlternatePage, Miss> {
        let first = self.request(target, SECOND_USER_AGENT, budget)?;
        let (page, checked) = self.follow_scripts(first, SECOND_USER_AGENT, budget)?;
        let via = if checked {
            "second client identity; the page's JavaScript check ran in an installed browser"
        } else {
            "second client identity"
        };
        Ok(AlternatePage {
            source_url: page.final_url.clone(),
            page,
            via: via.to_string(),
        })
    }
    // 스크립트 점검 응답과 같은 호스트 이동. 점검을 거쳤으면 true
    fn follow_scripts(
        &self,
        mut page: FetchedPage,
        agent: &str,
        budget: &Budget,
    ) -> Result<(FetchedPage, bool), Miss> {
        let mut checked = false;
        for _ in 0..MAX_SCRIPT_HOPS {
            let next = if page.challenge == Some(SCRIPT_CHECK) {
                checked = true;
                self.answer_script_check(&page, budget)?
            } else {
                match script_move_target(&page) {
                    Some(next) => next,
                    None => break,
                }
            };
            page = mark_login_wall(&page.final_url, self.request(&next, agent, budget)?);
        }
        Ok((page, checked))
    }
    fn answer_script_check(&self, page: &FetchedPage, budget: &Budget) -> Result<String, Miss> {
        let program = self
            .browser
            .as_ref()
            .map_err(|reason| Miss::refused(format!("{SCRIPT_CHECK} needs a browser: {reason}")))?;
        let plan = BrowserPlan {
            program,
            budget,
            allow_private: self.allow_private,
            max_bytes: self.opts.max_bytes,
        };
        let next = answer_check(plan, &page.final_url, &page.body)
            .map_err(|error| format!("{SCRIPT_CHECK} was not answered: {error}"))?;
        if same_host(&next, &page.final_url) {
            return Ok(next);
        }
        let reason = format!("{SCRIPT_CHECK} leads to another host");
        Err(Miss::refused(reason))
    }
    fn read_in_browser(
        &self,
        target: &str,
        saw_captcha: bool,
        budget: &Budget,
    ) -> Result<AlternatePage, Miss> {
        // 1) 시작해도 읽지 못할 조건
        let program = self.browser.as_ref().map_err(|reason| Miss {
            reason: reason.clone(),
            verdict: Verdict::NotAsked,
        })?;
        if saw_captcha {
            let reason = "not started, because the site asks for a CAPTCHA";
            return Err(Miss::refused(reason.to_string()));
        }
        let time = budget.remaining()?.saturating_sub(CLOSING_RESERVE);
        if time < MIN_BROWSER_TIME {
            let reason = "not started, because too little time was left";
            return Err(Miss::from(reason.to_string()));
        }

        // 2) 실행
        let limited = budget.capped(time);
        let plan = BrowserPlan {
            program,
            budget: &limited,
            allow_private: self.allow_private,
            max_bytes: self.opts.max_bytes,
        };
        let rendered = render_page(plan, target);

        // 3) 짧은 대기의 차단은 판단 보류
        let waited_fully = time >= FULL_BROWSER_TRIAL;
        let page = rendered.map_err(|reason| {
            if waited_fully && limited.remaining().is_err() {
                return Miss::refused(reason);
            }
            Miss::from(reason)
        })?;
        let is_waitable = page.challenge.is_some_and(|label| label != CAPTCHA_PAGE);
        if is_waitable && !waited_fully {
            return Err(Miss::from(refusal_text(&page)));
        }
        Ok(AlternatePage {
            source_url: page.final_url.clone(),
            page,
            via: "installed browser, headless with an empty profile".to_string(),
        })
    }
    fn start_archive(&self, target: &str, budget: &Budget) -> Result<ArchiveRun, Miss> {
        let target = ArchiveTarget::admit(target)?;
        let (hurry, gate) = mpsc::channel();
        let (sender, inbox) = mpsc::channel();
        let lookup = ArchiveLookup {
            root: self.archive_root,
            target,
            opts: self.opts.clone(),
            allow_private: self.allow_private,
            budget: budget.clone(),
        };
        let head_start = self.archive_head_start;
        let is_redial = is_redial_scope();
        thread::Builder::new()
            .name("web-archive".to_string())
            .spawn(move || {
                // 브라우저가 먼저 읽으면 요청 없이 종료
                if gate.recv_timeout(head_start) == Err(RecvTimeoutError::Disconnected) {
                    return;
                }
                let _scope = enter_cancel_scope(lookup.budget.cancel.clone());
                let _redial = enter_redial_scope(is_redial);
                // 수신자가 떠난 뒤의 결과는 버림
                let _ = sender.send(lookup.find());
            })
            .map_err(|error| format!("lookup thread could not start: {error}"))?;
        Ok(ArchiveRun { hurry, inbox })
    }
}

// 읽지 못한 단계의 사유와 그 뜻
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Verdict {
    // 물어볼 수 없던 단계
    #[default]
    NotAsked,
    // 상대의 분명한 거부나 부재
    Refused,
    // 연결 실패·시간 부족
    Unclear,
}
#[derive(Debug)]
struct Miss {
    reason: String,
    verdict: Verdict,
}
impl Miss {
    fn refused(reason: String) -> Self {
        Self {
            reason,
            verdict: Verdict::Refused,
        }
    }
}
impl From<String> for Miss {
    fn from(reason: String) -> Self {
        Self {
            reason,
            verdict: Verdict::Unclear,
        }
    }
}

// 실패 사유와, 더 나은 결과가 없을 때 쓸 짧은 페이지
#[derive(Default)]
struct Trail {
    failures: Vec<String>,
    thin: Option<AlternatePage>,
    saw_captcha: bool,
    second_identity: Verdict,
    browser: Verdict,
}
impl Trail {
    fn weigh(&mut self, step: Step, outcome: Result<AlternatePage, Miss>) -> Option<AlternatePage> {
        let miss = match outcome {
            Ok(found) if is_readable(&found.page) => return Some(found),
            Ok(found) => self.judge(found),
            Err(miss) => miss,
        };
        let label = match step {
            Step::SecondIdentity => {
                self.second_identity = miss.verdict;
                "Second client identity"
            }
            Step::Browser => {
                self.browser = miss.verdict;
                "Installed browser"
            }
        };
        self.failures.push(format!("{label}: {}", miss.reason));
        None
    }
    fn judge(&mut self, found: AlternatePage) -> Miss {
        let page = &found.page;
        self.saw_captcha |= page.challenge == Some(CAPTCHA_PAGE);
        if !is_refused(page) {
            self.thin.get_or_insert(found);
            return Miss::from("page with almost no text".to_string());
        }
        // 404나 500은 거부가 아닌 그 페이지의 상태
        let is_refusal = page.challenge.is_some_and(|label| label != LOGIN_WALL)
            || matches!(page.status, 403 | 429 | 503);
        let reason = refusal_text(page);
        if is_refusal {
            return Miss::refused(reason);
        }
        Miss::from(reason)
    }
    // 가장 강한 단계의 답이 기준, 짧아도 완성된 페이지가 있으면 거부가 아님
    fn is_refusal(&self) -> bool {
        let strongest = match self.browser {
            Verdict::NotAsked => self.second_identity,
            asked => asked,
        };
        let thin = self.thin.as_ref();
        strongest == Verdict::Refused && thin.is_none_or(|found| is_script_shell(&found.page))
    }
    fn to_refusal(&self, target: &str, tried_ms: u64) -> Refusal {
        let is_total = self.second_identity == Verdict::Refused && self.browser != Verdict::Unclear;
        Refusal::new(target, &self.failures, tried_ms, is_total)
    }
}
fn refusal_text(page: &FetchedPage) -> String {
    let label = page
        .challenge
        .map_or(String::new(), |label| format!(" ({label})"));
    format!("HTTP {}{label}", page.status)
}

fn is_refused(page: &FetchedPage) -> bool {
    page.challenge.is_some() || !(200..300).contains(&page.status)
}
fn is_readable(page: &FetchedPage) -> bool {
    !is_refused(page) && visible_length(page) >= READABLE_TEXT
}
// 스크립트 없는 짧은 페이지나 짧은 안내문은 완성된 페이지로 봄
pub fn is_script_shell(page: &FetchedPage) -> bool {
    if is_refused(page) || !page.is_html() {
        return false;
    }
    let html = page.body_text();
    if !html.to_ascii_lowercase().contains("<script") && script_move_target(page).is_none() {
        return false;
    }
    let text = html_to_text(&html);
    let length = text.trim().chars().count();
    let asks_for_scripts = text.to_ascii_lowercase().contains("javascript");
    length < READABLE_TEXT
        && (length == 0
            || asks_for_scripts
            || html.len() >= SHELL_BYTES
            || script_move_target(page).is_some())
}
// 거의 비어 있는 페이지를 본문으로 오해하지 않게 하는 안내 (정상 페이지는 None)
// - 짧은 정상 페이지는 스크립트 껍데기이거나 거부된 뒤에 받은 것일 때만 안내
pub fn thin_page_note(page: &FetchedPage, was_refused: bool) -> Option<String> {
    let length = visible_length(page);
    if length >= READABLE_TEXT || is_refused(page) {
        return None;
    }
    if is_script_shell(page) {
        return Some(format!(
            "[note: nearly no text ({length} chars); scripts fill this page and it could not be completed. Use the site's API or another URL; dump html shows the source]"
        ));
    }
    was_refused.then(|| {
        format!(
            "[note: nearly no text ({length} chars) after the site refused the first request; this may be a notice instead of the page. Use the site's API or another URL]"
        )
    })
}
fn visible_length(page: &FetchedPage) -> usize {
    if !page.is_html() {
        return page.body.len().saturating_mul(READABLE_TEXT);
    }
    html_to_text(&page.body_text()).trim().chars().count()
}
// 글 없는 껍데기 페이지가 스크립트나 meta로 가리키는 같은 호스트의 유일한 주소
fn script_move_target(page: &FetchedPage) -> Option<String> {
    if is_refused(page) || visible_length(page) >= READABLE_TEXT {
        return None;
    }
    let html = page.body_text();
    let mut targets: Vec<String> = SCRIPT_MOVE
        .captures_iter(&html)
        .chain(META_MOVE.captures_iter(&html))
        .map(|found| found[1].replace("&amp;", "&").replace("\\/", "/"))
        .map(|target| resolve_url(&page.final_url, &target))
        .collect();
    targets.sort();
    targets.dedup();
    let [target] = targets.as_slice() else {
        return None;
    };
    let moves = *target != page.final_url && same_host(target, &page.final_url);
    moves.then(|| target.clone())
}
fn same_host(left: &str, right: &str) -> bool {
    match (parse_url(left), parse_url(right)) {
        (Ok(left), Ok(right)) => {
            (left.scheme, left.host, left.port) == (right.scheme, right.host, right.port)
        }
        _ => false,
    }
}

// 4. Wayback Machine ----------------------------------------------------------
struct ArchiveRun {
    hurry: Sender<()>,
    inbox: Receiver<Result<AlternatePage, Miss>>,
}
impl ArchiveRun {
    fn finish(&mut self, budget: &Budget) -> Result<AlternatePage, Miss> {
        // 이미 시작했거나 끝난 조회에는 전달 실패가 정상
        let _ = self.hurry.send(());
        loop {
            let left = budget.remaining()?;
            match self
                .inbox
                .recv_timeout(left.min(Duration::from_millis(100)))
            {
                Ok(outcome) => return outcome,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    let reason = "lookup ended without a result";
                    return Err(Miss::from(reason.to_string()));
                }
            }
        }
    }
}

// 아카이브로 보내도 되는 주소
struct ArchiveTarget(String);
impl ArchiveTarget {
    fn admit(url: &str) -> Result<Self, Miss> {
        // fragment는 서버로 가지 않는 값이라 제외
        let url = url.split('#').next().unwrap_or(url);
        if carries_secret(url) {
            return Err(Miss {
                reason:
                    "skipped because the URL carries credentials or a token-like query parameter"
                        .to_string(),
                verdict: Verdict::NotAsked,
            });
        }
        Ok(Self(url.to_string()))
    }
}

struct ArchiveLookup {
    root: &'static str,
    target: ArchiveTarget,
    opts: FetchOptions,
    allow_private: bool,
    budget: Budget,
}
impl ArchiveLookup {
    // 최신 사본이 점검 페이지를 저장한 것이면 큰 사본만 다시 찾음 (length는 압축 크기)
    fn find(&self) -> Result<AlternatePage, Miss> {
        let mut last_refusal = "no archived snapshot with HTTP 200".to_string();
        let mut tried = String::new();
        for size_filter in ["", "&filter=length:%5Cd%7B5,%7D"] {
            let Some(timestamp) = self.newest_snapshot(size_filter)? else {
                break;
            };
            if timestamp == tried {
                break;
            }
            // id_ 형식: 아카이브 툴바·링크 재작성 없는 원본 본문
            let snapshot_url = format!("{}/web/{timestamp}id_/{}", self.root, self.target.0);
            let page = self.request(&snapshot_url)?;
            let has_text = visible_length(&page) >= READABLE_TEXT;
            if page.status < 400 && page.challenge.is_none() && has_text {
                let date = format!(
                    "{}-{}-{}",
                    &timestamp[0..4],
                    &timestamp[4..6],
                    &timestamp[6..8]
                );
                return Ok(AlternatePage {
                    page: FetchedPage {
                        final_url: self.target.0.clone(),
                        ..page
                    },
                    via: format!("Wayback Machine snapshot {date}; content may be outdated"),
                    source_url: snapshot_url,
                });
            }
            let label = page.challenge.unwrap_or("almost no text");
            last_refusal = format!(
                "snapshot {timestamp} returned HTTP {} ({label})",
                page.status
            );
            tried = timestamp;
        }
        Err(Miss::refused(last_refusal))
    }
    fn newest_snapshot(&self, size_filter: &str) -> Result<Option<String>, String> {
        let lookup = format!(
            "{}/cdx/search/cdx?url={}&fl=timestamp&filter=statuscode:200&limit=-1{size_filter}",
            self.root,
            percent_encode(&self.target.0)
        );
        let answer = self.request(&lookup)?;
        if answer.status >= 400 {
            return Err(format!("snapshot lookup returned HTTP {}", answer.status));
        }
        let text = answer.body_text();
        let timestamp = text
            .lines()
            .map(str::trim)
            .rfind(|stamp| stamp.len() == 14 && stamp.bytes().all(|byte| byte.is_ascii_digit()));
        Ok(timestamp.map(str::to_string))
    }
    fn request(&self, url: &str) -> Result<FetchedPage, String> {
        let left = self.budget.remaining()?;
        let options = FetchOptions {
            timeout_ms: (left.as_millis() as u64).max(1),
            ..self.opts.clone()
        };
        http_fetch(url, &options, self.allow_private)
    }
}

// 5. Shared request text ------------------------------------------------------
// userinfo와 매개변수 이름 검사 (인코딩된 주소 포함)
fn carries_secret(url: &str) -> bool {
    let mut text = url.to_string();
    for _ in 0..MAX_ENCODING_DEPTH {
        if names_a_secret(&text) {
            return true;
        }
        let decoded = percent_decode(&text);
        if decoded == text {
            return false;
        }
        text = decoded;
    }
    // 끝까지 풀리지 않는 주소는 확인 불가
    true
}
fn names_a_secret(text: &str) -> bool {
    let has_userinfo = text.split("://").skip(1).any(|rest| {
        let authority = rest.split(['/', '?', '#', '&']).next().unwrap_or(rest);
        authority.contains('@')
    });
    has_userinfo
        || text
            .split(['?', '&', ';', '#'])
            .skip(1)
            .filter_map(|pair| pair.split_once('='))
            .any(|(name, _)| is_secret_query_key(name))
}
// 서명·토큰·세션으로 보이는 이름
pub(super) fn is_secret_query_key(name: &str) -> bool {
    let name = name.trim().to_ascii_lowercase();
    SECRET_QUERY_KEYS.contains(&name.as_str())
        || SECRET_QUERY_PARTS.iter().any(|part| name.contains(part))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let code = text
            .get(index + 1..index + 3)
            .filter(|_| byte == b'%')
            .and_then(|digits| u8::from_str_radix(digits, 16).ok());
        decoded.push(code.unwrap_or(byte));
        index += if code.is_some() { 3 } else { 1 };
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
// RFC 3986 unreserved 외 모든 byte를 %XX로 (query 값 전체를 한 매개변수로 싣기 위함)
pub(super) fn percent_encode(text: &str) -> String {
    let mut encoded = String::with_capacity(text.len() * 3);
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::CLOUDFLARE_CHALLENGE;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    static BROWSER_TESTS: Mutex<()> = Mutex::new(());
    const NO_BROWSER: &str = "no installed Chromium-based browser was found";

    fn reply(status: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }
    fn article(word: &str) -> String {
        format!(
            "<html><body><p>{}</p></body></html>",
            format!("{word} ").repeat(60)
        )
    }
    // 응답을 받은 쪽이 기록을 바로 볼 수 있게 응답 전에 기록
    fn answer_client(
        mut stream: std::net::TcpStream,
        answer: fn(&str) -> String,
        log: &Mutex<Vec<String>>,
    ) {
        let mut request = String::new();
        let mut chunk = [0u8; 4096];
        while !request.contains("\r\n\r\n") {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(read) => request.push_str(&String::from_utf8_lossy(&chunk[..read])),
            }
        }
        let line = request.lines().next().unwrap_or_default().to_string();
        if !line.is_empty() && !line.contains("favicon") {
            log.lock().unwrap().push(line);
        }
        let _ = stream.write_all(answer(&request).as_bytes());
        let _ = stream.shutdown(std::net::Shutdown::Write);
        let _ = stream.read(&mut chunk);
    }
    // 받은 요청 줄을 순서대로 남기는 서버 (테스트 프로세스와 함께 종료)
    fn serve_site(answer: fn(&str) -> String) -> (&'static str, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let root = format!("http://{}", listener.local_addr().unwrap());
        let log = Arc::new(Mutex::new(Vec::new()));
        let shared_log = Arc::clone(&log);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let client_log = Arc::clone(&shared_log);
                thread::spawn(move || answer_client(stream, answer, &client_log));
            }
        });
        (Box::leak(root.into_boxed_str()), log)
    }
    fn options(timeout_ms: u64) -> FetchOptions {
        FetchOptions {
            timeout_ms,
            ..FetchOptions::default()
        }
    }
    fn climb(
        root: &'static str,
        browser: Result<PathBuf, String>,
        opts: &FetchOptions,
        key: &str,
    ) -> Result<AlternatePage, Vec<String>> {
        climb_to(&format!("{root}/page"), root, browser, opts, key)
    }
    fn climb_to(
        target: &str,
        root: &'static str,
        browser: Result<PathBuf, String>,
        opts: &FetchOptions,
        key: &str,
    ) -> Result<AlternatePage, Vec<String>> {
        Ladder {
            opts,
            allow_private: false,
            browser,
            archive_root: root,
            // 느린 PC에서도 브라우저가 먼저 끝나게 넉넉히
            archive_head_start: Duration::from_secs(60),
        }
        .climb(target, key, &Budget::start(opts.timeout_ms))
    }
    fn installed_for_test() -> Option<(PathBuf, MutexGuard<'static, ()>)> {
        let turn = BROWSER_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        let program = find_browser();
        if program.is_none() {
            eprintln!("skipped: {NO_BROWSER}");
        }
        program.map(|program| (program, turn))
    }
    fn own_profiles() -> usize {
        let prefix = format!("rust-fs-mcp-browser-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .count()
    }
    // 종료 중인 프로세스는 프로필 파일을 잡고 있어, 폴더 삭제가 전체 종료의 증거
    fn assert_browser_is_gone() {
        let started = Instant::now();
        while own_profiles() > 0 && started.elapsed() < Duration::from_secs(90) {
            thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(own_profiles(), 0, "browser profile left behind");
    }
    fn check_page(request: &str) -> String {
        if request.contains("solution=abcabc&token=t1&q=7") {
            return reply("200 OK", &article("solved"));
        }
        reply(
            "200 OK",
            r#"<html><head><title>Site</title><script>
            document.addEventListener("DOMContentLoaded", async () => {
                const form = document.forms[0];
                form.elements.namedItem("solution").value = await (async (part) => part + part)("abc");
                fetch("/beacon");
                form.requestSubmit();
            });</script></head><body><form hidden method="GET" action="/page">
            <input type="hidden" name="solution"/><input type="hidden" name="token" value="t1"/>
            <input type="hidden" name="q" value="7"/></form></body></html>"#,
        )
    }
    fn page_for_browsers_only(request: &str) -> String {
        if request.contains("Version/26.") {
            return reply("403 Forbidden", "Forbidden");
        }
        reply(
            "200 OK",
            "<html><body><p id=p></p><script>p.textContent = 'rendered '.repeat(60)</script></body></html>",
        )
    }
    fn endless_challenge(_request: &str) -> String {
        reply(
            "403 Forbidden",
            "<html><head><title>Just a moment...</title></head><body>Checking<script>window._cf_chl_opt = {}</script></body></html>",
        )
    }
    fn site_with_archive(request: &str) -> String {
        let line = request.lines().next().unwrap_or_default();
        if line.contains("/web/20260215201156id_/") {
            return reply("200 OK", &article("archived"));
        }
        if line.contains("/web/") {
            return check_page("");
        }
        if line.contains("/cdx/") && line.contains("length") {
            return reply("200 OK", "20260215201156\n");
        }
        if line.contains("/cdx/") {
            return reply("200 OK", "20261206053526\n");
        }
        reply("403 Forbidden", "Forbidden")
    }

    // 1. Order of steps -------------------------------------------------------
    #[test]
    fn second_identity_answers_without_browser_or_archive() {
        let (root, log) = serve_site(|request| {
            assert!(request.contains("Version/26.4 Safari"), "{request}");
            reply("200 OK", &article("plain"))
        });
        // 시작되면 실패할 실행 경로라, 성공 자체가 브라우저 미사용의 증거
        let absent = Ok(PathBuf::from("must-not-start.exe"));
        let found = climb(root, absent, &options(5_000), "order-a").unwrap();
        assert_eq!(found.via, "second client identity");
        assert!(found.page.body_text().contains("plain"));
        assert_eq!(*log.lock().unwrap(), ["GET /page HTTP/1.1"]);
    }
    #[test]
    fn missing_browser_goes_on_to_the_newest_real_snapshot() {
        let (root, log) = serve_site(site_with_archive);
        let started = Instant::now();
        let absent = Err(NO_BROWSER.to_string());
        let found = climb(root, absent, &options(10_000), "order-b").unwrap();
        assert!(found.via.contains("snapshot 2026-02-15"), "{}", found.via);
        assert_eq!(found.page.final_url, format!("{root}/page"));
        // 브라우저가 없으면 아카이브 선행 대기 없음
        assert!(started.elapsed() < Duration::from_secs(5));
        let log = log.lock().unwrap();
        let steps: Vec<&str> = log
            .iter()
            .map(|line| line.split('?').next().unwrap())
            .collect();
        assert_eq!(steps.len(), 5, "{steps:?}");
        assert!(steps[0].starts_with("GET /page"), "{steps:?}");
        assert!(steps[2].contains("/web/20261206053526id_/"), "{steps:?}");
        assert!(steps[4].contains("/web/20260215201156id_/"), "{steps:?}");
    }
    #[test]
    fn every_refusal_is_listed_with_its_reason() {
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                return reply("503 Service Unavailable", "offline");
            }
            endless_challenge(request)
        });
        let absent = Err(NO_BROWSER.to_string());
        let failures = climb(root, absent, &options(5_000), "order-c").unwrap_err();
        assert_eq!(
            failures,
            [
                format!("Second client identity: HTTP 403 ({CLOUDFLARE_CHALLENGE})"),
                format!("Installed browser: {NO_BROWSER}"),
                "Wayback Machine: snapshot lookup returned HTTP 503".to_string(),
            ]
        );
    }
    #[test]
    fn captcha_page_never_starts_the_browser() {
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                return reply("200 OK", "");
            }
            reply(
                "200 OK",
                "<html><title>Prove your humanity</title><body>Let us know you are a real human.<script src='https://www.google.com/recaptcha/api.js'></script></body></html>",
            )
        });
        let present = Ok(PathBuf::from("must-not-start.exe"));
        let failures = climb(root, present, &options(5_000), "order-d").unwrap_err();
        assert!(failures[0].contains(CAPTCHA_PAGE), "{failures:?}");
        assert!(failures[1].contains("asks for a CAPTCHA"), "{failures:?}");
    }
    #[test]
    fn short_page_is_used_only_when_nothing_better_exists() {
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                return reply("200 OK", "");
            }
            reply("200 OK", "<p>pong</p>")
        });
        let absent = Err(NO_BROWSER.to_string());
        let found = climb(root, absent, &options(5_000), "order-e").unwrap();
        assert!(found.page.body_text().contains("pong"));
        let note = thin_page_note(&found.page, true).unwrap();
        assert!(note.contains("(4 chars) after the site refused"), "{note}");
        assert_eq!(thin_page_note(&found.page, false), None);
    }
    #[test]
    fn empty_shells_and_login_pages_are_failures() {
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                return reply("200 OK", "");
            }
            let script = "x".repeat(SHELL_BYTES);
            reply("200 OK", &format!("<p>Skip</p><script>{script}</script>"))
        });
        let absent = Err(NO_BROWSER.to_string());
        let failures = climb(root, absent, &options(5_000), "order-f").unwrap_err();
        assert!(failures[0].contains("almost no text"), "{failures:?}");

        // 스크립트가 로그인으로 보내는 껍데기
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                return reply("200 OK", "");
            }
            if request.starts_with("GET /login") {
                return reply("200 OK", &format!("{}<input type=password>", article("hi")));
            }
            reply("200 OK", "<script>location.replace('/login')</script>")
        });
        let absent = Err(NO_BROWSER.to_string());
        let failures = climb(root, absent, &options(5_000), "order-g").unwrap_err();
        assert!(failures[0].contains("login page"), "{failures:?}");
    }
    #[test]
    fn browser_step_is_off_until_the_setting_turns_it_on() {
        let off = installed_browser(&WebSettings::default()).unwrap_err();
        assert!(off.contains("browser = true under [web]"), "{off}");
        let behind_proxy = WebSettings {
            browser: true,
            proxy: Some("http://127.0.0.1:8080".to_string()),
            ..WebSettings::default()
        };
        let skipped = installed_browser(&behind_proxy).unwrap_err();
        assert!(skipped.contains("bypass"), "{skipped}");
    }

    // 1-1. Remembered hosts ---------------------------------------------------
    fn refuse_without_snapshot(request: &str) -> String {
        if request.contains("/cdx/") {
            return reply("200 OK", "");
        }
        endless_challenge(request)
    }
    #[test]
    fn refused_host_fails_fast_until_a_named_retry() {
        let (root, log) = serve_site(refuse_without_snapshot);
        let absent = || Err(NO_BROWSER.to_string());
        let first = climb(root, absent(), &options(5_000), "memo-a").unwrap_err();
        let asked = log.lock().unwrap().len();

        // 1) 요청 없이 같은 사유
        let started = Instant::now();
        let second = climb(root, absent(), &options(5_000), "memo-a").unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(log.lock().unwrap().len(), asked);
        assert!(second[0].contains("timeoutMs 15000 or more"), "{second:?}");
        assert_eq!(second[1..], first);

        // 2) 안내한 timeoutMs는 처음부터 다시
        let retried = climb(root, absent(), &options(15_000), "memo-a").unwrap_err();
        assert_eq!(retried, first);
        assert_eq!(log.lock().unwrap().len(), asked * 2);
    }
    // 이름에 open이 든 페이지만 읽히고, 나머지는 사본만 있는 사이트
    fn mostly_refusing_site(request: &str) -> String {
        let line = request.lines().next().unwrap_or_default();
        if line.starts_with("GET /open") {
            return reply("200 OK", &article("open"));
        }
        site_with_archive(&request.replace("20261206053526", "20260215201156"))
    }
    #[test]
    fn one_refused_page_leaves_the_rest_of_the_host_live() {
        let (root, _) = serve_site(mostly_refusing_site);
        let read = |path: &str| {
            let absent = Err(NO_BROWSER.to_string());
            let target = format!("{root}/{path}");
            climb_to(&target, root, absent, &options(10_000), "memo-b").unwrap()
        };
        assert_eq!(read("open").via, "second client identity");
        assert!(read("closed").via.contains("Wayback Machine"));
        for path in ["open", "open/other"] {
            assert_eq!(read(path).via, "second client identity", "{path}");
        }

        // 여러 페이지의 거부도 최근 성공을 덮지 않음
        for path in ["closed", "closed/2", "closed/3"] {
            assert!(read(path).via.contains("Wayback Machine"), "{path}");
        }
        assert_eq!(read("open/new").via, "second client identity");
    }
    #[test]
    fn host_refuses_after_two_pages_without_an_answer_between() {
        let (root, log) = serve_site(mostly_refusing_site);
        // 아카이브의 응답이 사이트의 응답으로 세이지 않게
        let (archive_root, _) = serve_site(mostly_refusing_site);
        let read = |path: &str, key: &str| {
            let absent = Err(NO_BROWSER.to_string());
            let target = format!("{root}/{path}");
            let found = climb_to(&target, archive_root, absent, &options(10_000), key).unwrap();
            assert!(found.via.contains("Wayback Machine"), "{path}");
            let line = format!("GET /{path} HTTP/1.1");
            log.lock().unwrap().contains(&line)
        };

        // 1) 같은 페이지는 몇 번이어도 하나
        assert!(read("a", "memo-g"));
        assert!(read("a", "memo-g"));
        assert!(read("b", "memo-g"));
        assert!(!read("c", "memo-g"));

        // 2) 사이에 읽힌 응답
        let key = host_key(root).unwrap();
        assert!(read("d", &key));
        http_fetch(&format!("{root}/open"), &options(5_000), false).unwrap();
        assert!(read("e", &key));
        assert!(read("f", &key));
        assert!(!read("g", &key));
    }
    #[test]
    fn page_without_a_copy_on_a_refusing_host_is_asked_live() {
        let (root, log) = serve_site(|request| {
            if request.starts_with("GET /open") {
                return reply("200 OK", &article("open"));
            }
            refuse_without_snapshot(request)
        });
        let read = |path: &str| {
            let absent = Err(NO_BROWSER.to_string());
            let target = format!("{root}/{path}");
            climb_to(&target, root, absent, &options(5_000), "memo-h")
        };
        read("a").unwrap_err();
        read("b").unwrap_err();

        // 1) 새 페이지는 실제 응답의 사유
        let first = read("c").unwrap_err();
        assert!(first[0].starts_with("Second client identity"), "{first:?}");
        let asked = log.lock().unwrap().len();

        // 2) 같은 페이지는 요청 없는 실패
        let second = read("c").unwrap_err();
        assert!(second[0].contains("timeoutMs 15000 or more"), "{second:?}");
        assert_eq!(second[1..], first);
        assert_eq!(log.lock().unwrap().len(), asked);

        // 3) 열린 페이지는 읽힘
        assert_eq!(read("open").unwrap().via, "second client identity");
    }
    #[test]
    fn slow_archive_leaves_time_to_ask_a_refusing_host() {
        let (root, _) = serve_site(|request| {
            if request.starts_with("GET /open") {
                return reply("200 OK", &article("open"));
            }
            if request.contains("/cdx/") && request.contains("open") {
                thread::sleep(Duration::from_secs(8));
            }
            refuse_without_snapshot(request)
        });
        let read = |path: &str| {
            let absent = Err(NO_BROWSER.to_string());
            let target = format!("{root}/{path}");
            climb_to(&target, root, absent, &options(4_000), "memo-i")
        };
        read("a").unwrap_err();
        read("b").unwrap_err();
        assert_eq!(read("open").unwrap().via, "second client identity");
    }
    // 첫 조회 뒤 사본이 사라지는 아카이브
    static COPY_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
    #[test]
    fn refused_page_whose_copy_is_gone_is_asked_live_again() {
        let (root, log) = serve_site(|request| {
            let is_lookup = request.contains("/cdx/");
            if is_lookup && COPY_LOOKUPS.fetch_add(1, Ordering::Relaxed) > 0 {
                return reply("503 Service Unavailable", "offline");
            }
            mostly_refusing_site(request)
        });
        let read = || {
            let absent = Err(NO_BROWSER.to_string());
            climb(root, absent, &options(5_000), "memo-j")
        };
        let live = || {
            let log = log.lock().unwrap();
            log.iter()
                .filter(|line| line.starts_with("GET /page"))
                .count()
        };
        assert!(read().unwrap().via.contains("Wayback Machine"));
        read().unwrap_err();
        assert_eq!(live(), 2);
        let third = read().unwrap_err();
        assert!(third[0].contains("Not asked again"), "{third:?}");
        assert_eq!(live(), 2);
    }
    #[test]
    fn unclear_failure_is_not_remembered_as_a_refusal() {
        let (root, _) = serve_site(|_| reply("500 Internal Server Error", "broken"));
        let absent = Err(NO_BROWSER.to_string());
        assert!(climb(root, absent, &options(5_000), "memo-c").is_err());
        let learned = recall("memo-c", &format!("{root}/page"));
        assert!(learned.page_refusal.is_none() && learned.first_step.is_none());
    }
    #[test]
    fn plain_success_clears_a_refused_host() {
        let (root, _) = serve_site(|_| reply("200 OK", &article("open again")));
        let url = format!("{root}/page");
        let key = host_key(&url).unwrap();
        note_refusal(&key, Refusal::new(&url, &[], 20_000, true));
        http_fetch(&url, &options(5_000), false).unwrap();
        assert!(recall(&key, &url).page_refusal.is_none());
    }
    #[test]
    fn remembered_browser_that_is_gone_falls_back_to_the_other_step() {
        let (root, _) = serve_site(|_| reply("200 OK", &article("plain")));
        note_success("memo-d", Step::Browser);
        let absent = Err(NO_BROWSER.to_string());
        let found = climb(root, absent, &options(5_000), "memo-d").unwrap();
        assert_eq!(found.via, "second client identity");
        let learned = recall("memo-d", root);
        assert_eq!(learned.first_step, Some(Step::SecondIdentity));
    }
    #[test]
    fn remembered_browser_is_asked_first() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, log) = serve_site(page_for_browsers_only);
        climb(root, Ok(program.clone()), &options(20_000), "memo-e").unwrap();
        assert_eq!(log.lock().unwrap().len(), 2);
        let found = climb(root, Ok(program), &options(20_000), "memo-e").unwrap();
        assert!(found.via.contains("installed browser"), "{}", found.via);
        // 두 번째 신원을 건너뛴 요청 하나
        assert_eq!(log.lock().unwrap().len(), 3);
        assert_browser_is_gone();
    }

    // 2. Time limit -----------------------------------------------------------
    #[test]
    fn silent_site_ends_at_the_time_limit() {
        let (root, _) = serve_site(|_| {
            thread::sleep(Duration::from_secs(8));
            String::new()
        });
        let started = Instant::now();
        let absent = Err(NO_BROWSER.to_string());
        assert!(climb(root, absent, &options(700), "time-a").is_err());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    // 3. Installed browser ----------------------------------------------------
    #[test]
    fn script_check_is_answered_offline_and_replayed_by_the_client() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, log) = serve_site(check_page);
        let found = climb(root, Ok(program), &options(20_000), "live-a").unwrap();
        assert!(found.via.contains("JavaScript check"), "{}", found.via);
        assert!(found.page.body_text().contains("solved"));
        // 브라우저가 보낸 요청(/beacon 포함) 없음
        assert_eq!(
            *log.lock().unwrap(),
            [
                "GET /page HTTP/1.1",
                "GET /page?solution=abcabc&token=t1&q=7 HTTP/1.1"
            ]
        );
        assert_browser_is_gone();
    }
    // 동시 실행 상한의 두 배가 넘는 배치도 앞 실행의 뒷정리를 기다리지 않음
    #[test]
    fn many_checks_at_once_all_finish_in_time() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) = serve_site(check_page);
        let runs: Vec<_> = (0..10)
            .map(|_| {
                let program = program.clone();
                thread::spawn(move || climb(root, Ok(program), &options(20_000), "live-e"))
            })
            .collect();
        for run in runs {
            let found = run.join().unwrap().unwrap();
            assert!(found.page.body_text().contains("solved"));
        }
        assert_browser_is_gone();
    }
    #[test]
    fn script_check_leading_to_another_host_is_refused() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) =
            serve_site(|request| check_page(request).replace("/page\"", "http://a.test/\""));
        let opts = options(8_000);
        let ladder = Ladder {
            opts: &opts,
            allow_private: false,
            browser: Ok(program),
            archive_root: root,
            archive_head_start: ARCHIVE_HEAD_START,
        };
        let budget = Budget::start(8_000);
        let outcome = ladder.read_as_second_identity(&format!("{root}/page"), &budget);
        assert!(outcome.is_err_and(|miss| miss.reason.contains("another host")));
        assert_browser_is_gone();
    }
    #[test]
    fn page_for_browsers_only_is_rendered() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, log) = serve_site(page_for_browsers_only);
        let found = climb(root, Ok(program), &options(20_000), "live-b").unwrap();
        assert!(found.via.contains("installed browser"), "{}", found.via);
        assert!(html_to_text(&found.page.body_text()).contains("rendered rendered"));
        assert_eq!(log.lock().unwrap().len(), 2);
        assert_browser_is_gone();
    }
    #[test]
    fn endless_challenge_ends_in_time_and_is_named() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) = serve_site(endless_challenge);
        let started = Instant::now();
        let failures = climb(root, Ok(program), &options(16_000), "live-c").unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(17));
        assert_eq!(
            failures[1],
            format!("Installed browser: HTTP 403 ({CLOUDFLARE_CHALLENGE})")
        );
        assert_browser_is_gone();
    }
    // 아카이브 조회가 브라우저 종료 뒤의 남은 시간보다 오래 걸려도 결과가 준비됨
    #[test]
    fn slow_archive_runs_while_the_browser_is_still_waiting() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) = serve_site(|request| {
            if request.contains("/cdx/") {
                thread::sleep(Duration::from_secs(2));
            }
            if request.starts_with("GET /page") {
                return endless_challenge(request);
            }
            site_with_archive(&request.replace("20261206053526", "20260215201156"))
        });
        let opts = options(12_000);
        let ladder = Ladder {
            opts: &opts,
            allow_private: false,
            browser: Ok(program),
            archive_root: root,
            archive_head_start: Duration::from_secs(1),
        };
        let budget = Budget::start(opts.timeout_ms);
        let found = ladder.climb(&format!("{root}/page"), "live-f", &budget);
        assert!(found.is_ok_and(|found| found.via.contains("Wayback Machine")));
        assert_browser_is_gone();
    }
    #[test]
    fn cancel_ends_a_running_browser() {
        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) = serve_site(endless_challenge);
        let flag = Arc::new(AtomicBool::new(false));
        let _scope = enter_cancel_scope(Some(Arc::clone(&flag)));
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_secs(3));
            flag.store(true, Ordering::Relaxed);
            Instant::now()
        });
        let failures = climb(root, Ok(program), &options(60_000), "live-d").unwrap_err();
        let cancelled_at = canceller.join().unwrap();
        assert!(cancelled_at.elapsed() < Duration::from_secs(2));
        assert!(
            failures[1].starts_with("Installed browser:"),
            "{failures:?}"
        );
        assert_browser_is_gone();
    }

    // 4. Script moves ---------------------------------------------------------
    #[test]
    fn script_moves_follow_only_one_same_host_target() {
        let page_of = |body: &str| FetchedPage {
            status: 200,
            content_type: "text/html".to_string(),
            body: body.as_bytes().to_vec(),
            final_url: "https://site.test/a/1/".to_string(),
            challenge: None,
        };
        for body in [
            r#"<x-call method="location.replace(&quot;/a/1/title/?x=1&amp;y=2&quot;)"></x-call>"#,
            r#"<script>window.location.assign("https:\/\/site.test\/a\/1\/title\/?x=1&y=2")</script>"#,
            r#"<meta http-equiv="refresh" content="0; url=/a/1/title/?x=1&amp;y=2">"#,
        ] {
            assert_eq!(
                script_move_target(&page_of(body)).as_deref(),
                Some("https://site.test/a/1/title/?x=1&y=2"),
                "{body}"
            );
        }
        let long_text = format!(
            "{}<script>location.replace('/b')</script>",
            "word ".repeat(60)
        );
        for body in [
            "<script>location.replace('https://other.test/')</script>",
            "<script>location.replace('/a/1/')</script>",
            "<script>location.replace('/b');location.assign('/c')</script>",
            "<script>location.replace('javascript:alert(1)')</script>",
            "<meta http-equiv='refresh' content='300'>",
            long_text.as_str(),
        ] {
            assert_eq!(script_move_target(&page_of(body)), None, "{body}");
        }
    }

    fn html_page(url: &str, body: &str) -> FetchedPage {
        FetchedPage {
            status: 200,
            content_type: "text/html".to_string(),
            body: body.as_bytes().to_vec(),
            final_url: url.to_string(),
            challenge: None,
        }
    }
    fn finish(
        root: &'static str,
        browser: Result<PathBuf, String>,
        body: &str,
        key: &str,
    ) -> Option<AlternatePage> {
        let opts = options(20_000);
        let ladder = Ladder {
            opts: &opts,
            allow_private: false,
            browser,
            archive_root: root,
            archive_head_start: Duration::from_secs(60),
        };
        let origin = html_page(&format!("{root}/page"), body);
        ladder.finish(&origin, key, &Budget::start(opts.timeout_ms))
    }
    #[test]
    fn only_shells_that_need_a_script_are_finished() {
        let large_shell = format!("<p>Try again</p><script>{}</script>", "x".repeat(30_000));
        for (body, expected) in [
            ("<div id=root></div><script src=a.js></script>", true),
            (
                "<noscript>You need to enable JavaScript to run this app.</noscript><script src=a.js></script>",
                true,
            ),
            ("<p>Go</p><script>location.replace('/b')</script>", true),
            (large_shell.as_str(), true),
            ("<p>pong</p>", false),
            ("<p>All systems up</p><script src=count.js></script>", false),
            (article("word").as_str(), false),
        ] {
            let page = html_page("https://site.test/a", body);
            assert_eq!(is_script_shell(&page), expected, "{body:.80}");
        }
        let refused = FetchedPage {
            status: 404,
            ..html_page("https://site.test/a", "<script></script>")
        };
        assert!(!is_script_shell(&refused));
        // loopback 개발 서버의 껍데기는 원 응답 그대로
        let local = html_page("http://127.0.0.1:9/", "<script src=a.js></script>");
        assert!(finish_page(&local, &options(1_000), false).is_none());
    }
    #[test]
    fn script_move_is_finished_without_a_browser() {
        let (root, log) = serve_site(|request| {
            assert!(request.contains("Chrome/"), "{request}");
            reply("200 OK", &article("moved"))
        });
        let present = Ok(PathBuf::from("must-not-start.exe"));
        let shell = "<p>Skip</p><script>location.replace('/page/title')</script>";
        let found = finish(root, present, shell, "finish-a").unwrap();
        assert!(found.page.body_text().contains("moved"));
        assert_eq!(*log.lock().unwrap(), ["GET /page/title HTTP/1.1"]);
    }
    #[test]
    fn script_drawn_page_is_finished_in_the_browser_and_never_from_the_archive() {
        let shell = "<div id=root></div><script src=a.js></script>";
        let (root, log) = serve_site(site_with_archive);
        let absent = Err(NO_BROWSER.to_string());
        assert!(finish(root, absent, shell, "finish-b").is_none());
        assert!(log.lock().unwrap().is_empty());

        let Some((program, _turn)) = installed_for_test() else {
            return;
        };
        let (root, _) = serve_site(page_for_browsers_only);
        let found = finish(root, Ok(program), shell, "finish-c").unwrap();
        assert!(html_to_text(&found.page.body_text()).contains("rendered rendered"));
        assert_browser_is_gone();
    }

    // 5. Targets kept away from every step ------------------------------------
    #[test]
    fn skips_loopback_hosts_without_network() {
        for url in [
            "http://127.0.0.1:8080/page",
            "http://localhost/x",
            "http://[::1]:3000/",
            "http://[0:0:0:0:0:0:0:1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://127.1.2.3/",
        ] {
            let failures = fetch_alternate(url, &FetchOptions::default(), false).unwrap_err();
            assert!(failures[0].contains("loopback"), "{url}: {failures:?}");
        }
    }

    #[test]
    fn secret_url_uses_every_step_but_the_archive() {
        let absent = || Err(NO_BROWSER.to_string());
        let (root, _) = serve_site(|_| reply("200 OK", &article("signed")));
        let target = format!("{root}/doc?token=DUMMY");
        let found = climb_to(&target, root, absent(), &options(5_000), "secret-a").unwrap();
        assert_eq!(found.via, "second client identity");

        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "dummy:dummy";
        let (root, log) = serve_site(site_with_archive);
        let address = root.strip_prefix("http://").unwrap();
        for (target, key) in [
            (format!("{root}/doc?token=DUMMY"), "secret-b"),
            (format!("{root}/f?X-Amz-Signature=DUMMY&b=1"), "secret-c"),
            (format!("http://{login}@{address}/doc"), "secret-d"),
        ] {
            let failures = climb_to(&target, root, absent(), &options(5_000), key).unwrap_err();
            assert_eq!(failures.len(), 3, "{failures:?}");
            assert!(failures[0].contains("HTTP 403"), "{failures:?}");
            assert!(failures[2].contains("token-like query"), "{failures:?}");
            assert!(!failures.concat().contains("DUMMY"), "{failures:?}");
            assert!(!failures.concat().contains(login), "{failures:?}");
        }
        let log = log.lock().unwrap();
        assert!(
            log.iter()
                .all(|line| !line.contains("/cdx/") && !line.contains("/web/"))
        );
    }
    // 아카이브 요청 원문을 기록하는 사이트
    static ARCHIVE_REQUESTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn site_moving_to_a_secret_address(request: &str) -> String {
        let line = request.lines().next().unwrap_or_default();
        let shell = "<p>Skip</p><script>location.replace('/next?token=DUMMY')</script>";
        if line.starts_with("GET /cdx/") || line.starts_with("GET /web/") {
            ARCHIVE_REQUESTS.lock().unwrap().push(request.to_string());
            return reply("200 OK", "");
        }
        if line.starts_with("GET /redirect") {
            return "HTTP/1.1 302 Found\r\nLocation: /shell?session=DUMMY\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        }
        if line.starts_with("GET /fragment") {
            return "HTTP/1.1 302 Found\r\nLocation: /shell#access_token=DUMMY\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string();
        }
        if line.starts_with("GET /shell") {
            return reply("200 OK", shell);
        }
        endless_challenge(request)
    }
    #[test]
    fn no_route_brings_a_secret_address_to_the_archive() {
        let (root, log) = serve_site(site_moving_to_a_secret_address);
        let opts = options(5_000);
        let ladder = Ladder {
            opts: &opts,
            allow_private: false,
            browser: Err(NO_BROWSER.to_string()),
            archive_root: root,
            archive_head_start: Duration::from_secs(60),
        };
        let archive_requests = || ARCHIVE_REQUESTS.lock().unwrap().len();

        // 1) 요청·이동 주소에 비밀값이면 조회 없음
        for (path, key) in [("shell?token=DUMMY", "route-a"), ("redirect", "route-b")] {
            let origin = http_fetch(&format!("{root}/{path}"), &opts, false).unwrap();
            assert!(origin.final_url.contains("=DUMMY"), "{}", origin.final_url);
            let budget = Budget::start(opts.timeout_ms);
            assert!(ladder.finish(&origin, key, &budget).is_none());
            assert_eq!(archive_requests(), 0, "{path}");
        }

        // 2) 기억된 거부의 비밀 주소
        let secret = format!("{root}/page?token=DUMMY");
        let budget = Budget::start(opts.timeout_ms);
        assert!(ladder.climb(&secret, "route-a", &budget).is_err());
        assert_eq!(archive_requests(), 0);

        // 3) 스크립트 이동 뒤 원 주소만 조회
        for (path, key) in [("shell", "route-c"), ("fragment", "route-d")] {
            let origin = http_fetch(&format!("{root}/{path}"), &opts, false).unwrap();
            let budget = Budget::start(opts.timeout_ms);
            assert!(ladder.finish(&origin, key, &budget).is_none());
        }
        let requests = ARCHIVE_REQUESTS.lock().unwrap();
        assert!(!requests.is_empty());
        for request in requests.iter() {
            assert!(!request.contains("DUMMY"), "{request}");
            assert!(!request.to_lowercase().contains("referer"), "{request}");
        }
        assert!(
            log.lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("/next?token"))
        );
    }
    #[test]
    fn remembered_reasons_hold_no_address() {
        let (root, _) = serve_site(endless_challenge);
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let archive_root: &'static str =
            Box::leak(format!("http://{}", dead.local_addr().unwrap()).into_boxed_str());
        drop(dead);
        let opts = options(5_000);
        let absent = || Err(NO_BROWSER.to_string());
        let target = format!("{root}/private-path?q=PRIVATE");
        climb_to(&target, archive_root, absent(), &opts, "memo-f").unwrap_err();
        let remembered = climb_to(&target, archive_root, absent(), &opts, "memo-f").unwrap_err();
        assert!(remembered[3].contains("Wayback Machine"), "{remembered:?}");
        let text = remembered.concat();
        assert!(
            !text.contains("PRIVATE") && !text.contains("private-path"),
            "{text}"
        );
    }
    #[test]
    fn flags_token_like_query_keys_only() {
        for url in [
            "https://h/p?access_token=x",
            "https://h/p?q=1&Code=abc",
            "https://h/p?sessionId=1",
            "https://h/p?apiKey=1",
        ] {
            assert!(carries_secret(url), "{url}");
        }
        for url in [
            "https://h/p",
            "https://h/p?q=rust&page=2",
            "https://h/p?id=5#access_token=fragment-only",
            "https://h/100%/tour?mail=a%40b.test",
        ] {
            let admitted = ArchiveTarget::admit(url).ok().unwrap();
            assert_eq!(admitted.0, url.split('#').next().unwrap());
        }
    }
    #[test]
    fn hidden_secret_names_are_found_too() {
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "dummy:dummy";
        let nested = |url: &str, depth: usize| {
            (0..depth).fold(url.to_string(), |inner, _| {
                format!("https://h/go?to={}", percent_encode(&inner))
            })
        };
        for url in [
            "https://h/p?%74oken=1".to_string(),
            "https://h/p;jsessionid=1?q=2".to_string(),
            format!("https://{login}@h/p"),
            format!("https://h/go?to=https://{login}@h/p"),
            nested("https://h/p?token=1", 1),
            nested("https://h/p#access_token=1", 2),
            nested(&format!("https://{login}@h/p"), 2),
            nested("https://h/p?q=1", MAX_ENCODING_DEPTH + 1),
        ] {
            let refused = ArchiveTarget::admit(&url).err().unwrap();
            assert_eq!(refused.verdict, Verdict::NotAsked, "{url}");
        }
    }

    #[test]
    fn percent_encodes_query_values() {
        assert_eq!(
            percent_encode("https://medium.com/@a/b?c=1&d"),
            "https%3A%2F%2Fmedium.com%2F%40a%2Fb%3Fc%3D1%26d"
        );
    }
}

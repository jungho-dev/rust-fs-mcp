//! host_memory.rs
//! core::web::host_memory
//!
//! What recent fallback runs learned about a host, kept for a few minutes, for every site alike.
//! A step that worked is asked first next time. A refusal belongs to its page. The host itself counts
//! as refusing only after every step refused two different pages, with no step that worked still
//! remembered. A readable answer clears every refusal of the host, and a clearly longer timeoutMs
//! passes over them.
//! Keys are host:port, a page is kept only as a hash, and an address inside a reason is cut down to
//! its host, so no URL stays here.
//!

use super::fallback::is_script_shell;
use super::http::{FetchedPage, parse_url};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const LIFETIME: Duration = Duration::from_secs(300);
const MAX_HOSTS: usize = 64;
const MAX_PAGES: usize = 8;
// 호스트 전체의 거부로 보는 페이지 수
const HOST_REFUSAL_PAGES: usize = 2;
const MAX_REASON_CHARS: usize = 300;
// 이만큼 긴 timeoutMs는 다시 시도하라는 뜻
const RETRY_MARGIN_MS: u64 = 5_000;

// 오래된 순서
static HOSTS: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

struct Entry {
    key: String,
    success: Option<Success>,
    // 페이지마다 하나, 오래된 순서
    refusals: Vec<Refusal>,
}
struct Success {
    since: Instant,
    first_step: Step,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Step {
    SecondIdentity,
    Browser,
}
#[derive(Debug, Default)]
pub(super) struct Learned {
    pub(super) first_step: Option<Step>,
    pub(super) page_refusal: Option<Refusal>,
    pub(super) host_refusal: Option<Refusal>,
}

// 1. Refusal ------------------------------------------------------------------
#[derive(Clone, Debug)]
pub(super) struct Refusal {
    page: u64,
    since: Instant,
    reasons: Vec<String>,
    tried_ms: u64,
    // 모든 단계의 거부
    is_total: bool,
    // 아카이브에서도 못 찾은 사유
    missing: Option<String>,
}
impl Refusal {
    pub(super) fn new(target: &str, reasons: &[String], tried_ms: u64, is_total: bool) -> Self {
        Self {
            page: hash_page(target),
            since: Instant::now(),
            reasons: reasons.iter().map(|reason| clip(reason)).collect(),
            tried_ms,
            is_total,
            missing: None,
        }
    }
    pub(super) fn is_retried_by(&self, timeout_ms: u64) -> bool {
        timeout_ms >= self.tried_ms.saturating_add(RETRY_MARGIN_MS)
    }
    pub(super) fn describe(&self) -> Vec<String> {
        let retry_ms = self
            .tried_ms
            .saturating_add(2 * RETRY_MARGIN_MS)
            .div_ceil(RETRY_MARGIN_MS)
            .saturating_mul(RETRY_MARGIN_MS);
        let headline = format!(
            "Not asked again: this page was refused {} s ago and that is remembered for {} minutes; timeoutMs {retry_ms} or more tries every step again",
            self.since.elapsed().as_secs(),
            LIFETIME.as_secs() / 60
        );
        [headline]
            .into_iter()
            .chain(self.reasons.iter().cloned())
            .collect()
    }
    pub(super) fn missing_reason(&self) -> Option<&str> {
        self.missing.as_deref()
    }
}
// 사유 속 주소는 호스트까지만 남김
fn clip(reason: &str) -> String {
    let mut kept = String::new();
    let mut rest = reason;
    while let Some(index) = rest.find("://") {
        let (before, tail) = rest.split_at(index + 3);
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '<' | '>' | ')'))
            .unwrap_or(tail.len());
        let (address, after) = tail.split_at(end);
        let authority = address.split(['/', '?', '#']).next().unwrap_or(address);
        let host = authority
            .rsplit_once('@')
            .map_or(authority, |(_, host)| host);
        kept.push_str(before);
        kept.push_str(host);
        rest = after;
    }
    kept.push_str(rest);
    kept.chars().take(MAX_REASON_CHARS).collect()
}
// 같은 페이지의 다른 표기(fragment, 호스트 대소문자, 빈 경로)는 한 값
fn hash_page(target: &str) -> u64 {
    let page = parse_url(target).map_or_else(|_| target.to_string(), |parts| parts.uri.to_string());
    let mut hasher = DefaultHasher::new();
    page.hash(&mut hasher);
    hasher.finish()
}

// 2. Store --------------------------------------------------------------------
pub(super) fn host_key(url: &str) -> Option<String> {
    let parts = parse_url(url).ok()?;
    Some(format!("{}:{}", parts.host, parts.port))
}
fn lock_fresh() -> MutexGuard<'static, Vec<Entry>> {
    let mut hosts = HOSTS.lock().unwrap_or_else(PoisonError::into_inner);
    for entry in hosts.iter_mut() {
        let success = entry.success.take();
        entry.success = success.filter(|success| success.since.elapsed() < LIFETIME);
        entry
            .refusals
            .retain(|refusal| refusal.since.elapsed() < LIFETIME);
    }
    hosts.retain(|entry| entry.success.is_some() || !entry.refusals.is_empty());
    hosts
}
pub(super) fn recall(key: &str, target: &str) -> Learned {
    let hosts = lock_fresh();
    let Some(entry) = hosts.iter().find(|entry| entry.key == key) else {
        return Learned::default();
    };
    let page = hash_page(target);
    let page_refusal = entry.refusals.iter().find(|refusal| refusal.page == page);
    let total = || entry.refusals.iter().filter(|refusal| refusal.is_total);
    let is_host_refusing = entry.success.is_none() && total().count() >= HOST_REFUSAL_PAGES;
    // 가장 오래 기다린 거부가 재시도 기준
    let longest = total().max_by_key(|refusal| refusal.tried_ms);
    Learned {
        first_step: entry.success.as_ref().map(|success| success.first_step),
        page_refusal: page_refusal.cloned(),
        host_refusal: longest.filter(|_| is_host_refusing).map(|refusal| Refusal {
            missing: None,
            ..refusal.clone()
        }),
    }
}
pub(super) fn note_success(key: &str, step: Step) {
    let mut hosts = lock_fresh();
    let entry = renew_entry(&mut hosts, key);
    entry.refusals.clear();
    entry.success = Some(Success {
        since: Instant::now(),
        first_step: step,
    });
}
pub(super) fn note_refusal(key: &str, refusal: Refusal) {
    let mut hosts = lock_fresh();
    let entry = renew_entry(&mut hosts, key);
    entry.refusals.retain(|known| known.page != refusal.page);
    if entry.refusals.len() >= MAX_PAGES {
        entry.refusals.remove(0);
    }
    entry.refusals.push(refusal);
}
// 가장 최근 자리로 옮긴 호스트 항목
fn renew_entry<'a>(hosts: &'a mut Vec<Entry>, key: &str) -> &'a mut Entry {
    let known = hosts.iter().position(|entry| entry.key == key);
    let entry = known.map_or_else(
        || Entry {
            key: key.to_string(),
            success: None,
            refusals: Vec::new(),
        },
        |index| hosts.remove(index),
    );
    if hosts.len() >= MAX_HOSTS {
        hosts.remove(0);
    }
    let last = hosts.len();
    hosts.push(entry);
    &mut hosts[last]
}
// 거부로 볼 수 없는 실패
pub(super) fn note_unclear(key: &str, target: &str, browser_failed: bool) {
    let page = hash_page(target);
    let mut hosts = lock_fresh();
    let Some(entry) = hosts.iter_mut().find(|entry| entry.key == key) else {
        return;
    };
    entry.refusals.retain(|refusal| refusal.page != page);
    // 멈춘 브라우저가 다음 호출의 시간을 다시 쓰지 않게
    if let Some(success) = entry.success.as_mut().filter(|_| browser_failed) {
        success.first_step = Step::SecondIdentity;
    }
}
// 거부된 페이지의 사본 없음
pub(super) fn note_missing(key: &str, target: &str, reason: &str) {
    let page = hash_page(target);
    let mut hosts = lock_fresh();
    let entry = hosts.iter_mut().find(|entry| entry.key == key);
    let refusals = entry.map_or_else(Default::default, |entry| entry.refusals.iter_mut());
    for refusal in refusals.filter(|refusal| refusal.page == page) {
        refusal.missing = Some(clip(reason));
    }
}
pub(super) fn clear_refusals(key: &str) {
    let mut hosts = lock_fresh();
    if let Some(entry) = hosts.iter_mut().find(|entry| entry.key == key) {
        entry.refusals.clear();
    }
}
// 읽을 수 있는 응답을 준 호스트의 거부 삭제
pub(super) fn note_answer(url: &str, page: &FetchedPage) {
    let has_refusals = |key: &String| {
        lock_fresh()
            .iter()
            .any(|entry| entry.key == *key && !entry.refusals.is_empty())
    };
    let Some(key) = host_key(url).filter(has_refusals) else {
        return;
    };
    let is_answer = page.challenge.is_none() && (200..300).contains(&page.status);
    if is_answer && !is_script_shell(page) {
        clear_refusals(&key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refuse(key: &str, target: &str, tried_ms: u64) {
        let reasons = ["step: HTTP 403".to_string()];
        note_refusal(key, Refusal::new(target, &reasons, tried_ms, true));
    }
    fn is_host_refusing(key: &str) -> bool {
        recall(key, "http://memo.test/new").host_refusal.is_some()
    }
    fn page(status: u16, body: &str) -> FetchedPage {
        FetchedPage {
            status,
            content_type: "text/html".to_string(),
            body: body.as_bytes().to_vec(),
            final_url: "http://memo-answer.test/a".to_string(),
            challenge: None,
        }
    }

    #[test]
    fn store_is_bounded_and_drops_the_oldest_host() {
        // 공유 목록을 밀어내지 않는 자체 목록
        let mut hosts = Vec::new();
        for index in 0..MAX_HOSTS + 5 {
            renew_entry(&mut hosts, &format!("bound-{index}"));
        }
        renew_entry(&mut hosts, "bound-9");
        assert_eq!(hosts.len(), MAX_HOSTS);
        assert_eq!(hosts[0].key, "bound-5");
        assert_eq!(hosts[MAX_HOSTS - 1].key, "bound-9");
    }
    #[test]
    fn success_and_refusals_end_after_their_own_lifetime() {
        let (key, target) = ("lifetime:443", "http://memo.test/a");
        note_success(key, Step::Browser);
        refuse(key, target, 1_000);
        refuse(key, "http://memo.test/b", 1_000);
        assert!(!is_host_refusing(key));
        let mut hosts = lock_fresh();
        let entry = hosts.iter_mut().find(|entry| entry.key == key).unwrap();
        entry.success.as_mut().unwrap().since -= LIFETIME;
        drop(hosts);
        let learned = recall(key, target);
        assert_eq!(learned.first_step, None);
        assert!(learned.page_refusal.is_some() && learned.host_refusal.is_some());

        let mut hosts = lock_fresh();
        let entry = hosts.iter_mut().find(|entry| entry.key == key).unwrap();
        entry.refusals[0].since -= LIFETIME;
        drop(hosts);
        let learned = recall(key, target);
        assert!(learned.page_refusal.is_none() && learned.host_refusal.is_none());
        clear_refusals(key);
        assert!(lock_fresh().iter().all(|entry| entry.key != key));
    }
    #[test]
    fn refused_pages_are_bounded_and_kept_per_page() {
        let key = "missing:443";
        let address = |index: usize| format!("http://memo.test/{index}");
        for index in 0..=MAX_PAGES {
            refuse(key, &address(index), 1_000);
            note_missing(key, &address(index), "no copy");
        }
        assert!(recall(key, &address(0)).page_refusal.is_none());
        let kept = recall(key, &address(1)).page_refusal.unwrap();
        assert_eq!(kept.missing_reason(), Some("no copy"));
        let host = recall(key, &address(0)).host_refusal.unwrap();
        assert_eq!(host.missing_reason(), None);
        note_unclear(key, &address(1), false);
        assert!(recall(key, &address(1)).page_refusal.is_none());
        assert!(recall(key, &address(2)).page_refusal.is_some());
        clear_refusals(key);
    }
    #[test]
    fn only_different_pages_refused_by_every_step_count_for_the_host() {
        let key = "count:80";
        for same in [
            "http://memo.test",
            "http://MEMO.test/",
            "http://memo.test/#a",
        ] {
            refuse(key, same, 20_000);
            assert!(recall(key, "http://memo.test/").page_refusal.is_some());
        }
        let partial = Refusal::new("http://memo.test/b", &[], 1_000, false);
        note_refusal(key, partial);
        assert!(!is_host_refusing(key));
        refuse(key, "http://memo.test/c", 1_000);
        // 가장 긴 시도보다 길어야 재시도
        let host = recall(key, "http://memo.test/new").host_refusal.unwrap();
        assert!(!host.is_retried_by(24_000) && host.is_retried_by(25_000));
        clear_refusals(key);
    }
    #[test]
    fn refusal_and_unclear_failure_keep_a_recent_success() {
        let key = "success:80";
        note_success(key, Step::Browser);
        refuse(key, "http://memo.test/a", 1_000);
        refuse(key, "http://memo.test/b", 1_000);
        let first_step = || recall(key, "http://memo.test/new").first_step;
        assert_eq!(first_step(), Some(Step::Browser));
        note_unclear(key, "http://memo.test/c", false);
        assert_eq!(first_step(), Some(Step::Browser));
        note_unclear(key, "http://memo.test/c", true);
        assert_eq!(first_step(), Some(Step::SecondIdentity));
        assert!(!is_host_refusing(key));
    }
    #[test]
    fn reasons_keep_hosts_but_no_addresses() {
        // 주소에 로그인 정보가 든 글자를 소스에 남기지 않는다
        let login = "dummy:dummy";
        let reason = format!(
            "HTTP request to https://{login}@h.test:8443/a?token=1 failed: for uri (https://h.test/b): reset"
        );
        assert_eq!(
            clip(&reason),
            "HTTP request to https://h.test:8443 failed: for uri (https://h.test): reset"
        );
        assert_eq!(clip(&"x".repeat(9_000)).len(), MAX_REASON_CHARS);
    }
    #[test]
    fn only_a_clearly_longer_time_limit_is_a_retry() {
        let refusal = Refusal::new("http://memo.test/", &[], 19_700, true);
        assert!(!refusal.is_retried_by(20_000));
        assert!(refusal.is_retried_by(29_700));
        assert!(refusal.describe()[0].contains("timeoutMs 30000 or more"));
    }
    #[test]
    fn readable_answer_clears_the_host_and_a_refusal_does_not() {
        let (url, key) = ("http://memo-answer.test/other", "memo-answer.test:80");
        refuse(key, "http://memo-answer.test/a", 1_000);
        refuse(key, "http://memo-answer.test/b", 1_000);
        note_answer(url, &page(403, "Forbidden"));
        note_answer(url, &page(200, "<script src=a.js></script>"));
        note_answer("http://memo-else.test/", &page(200, "<p>fine</p>"));
        assert!(is_host_refusing(key));
        note_answer(url, &page(200, "<p>fine</p>"));
        assert!(!is_host_refusing(key));
    }
}

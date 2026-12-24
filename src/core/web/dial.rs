//! dial.rs
//! core::web::dial
//!
//! TCP connect step in front of every web request. The addresses of a host are raced, each within
//! CONNECT_LIMIT, so a firewall that silently drops packets costs seconds instead of the whole
//! timeoutMs, and the request goes to the address that answered.
//! A host whose addresses all timed out is dialed again in the background once another host has
//! answered. Only a second full timeout is remembered, for DROP_LIFETIME, and fails at once.
//! That memory holds for the addresses and the local network that failed, and gives way to a
//! connection made meanwhile and to a caller that asks to redial.
//! A refused port, a TLS error, and an HTTP error are never remembered.
//!

use super::http::{UrlParts, classify_detail, is_public_ip};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

// Windows는 닫힌 포트의 거부도 2초 뒤에 알림
const CONNECT_LIMIT: Duration = Duration::from_millis(2_500);
// 다음 주소를 함께 시도하기까지의 간격
const STAGGER: Duration = Duration::from_millis(150);
const RACE_WIDTH: usize = 6;
const MAX_CONTROLS: usize = 4;
const DROP_LIFETIME: Duration = Duration::from_secs(300);
const OPEN_LIFETIME: Duration = Duration::from_secs(60);
pub(super) const HOST_DROPPED: &str = "connect timed out (host unreachable from this network)";

pub(super) static DIALER: Dialer = Dialer::new();

// 대상 주소별 로컬 발신 주소, 경로가 없으면 None
type Routes = BTreeMap<SocketAddr, Option<IpAddr>>;

pub(super) struct Dialer {
    memory: Mutex<DialMemory>,
}
struct DialMemory {
    // host:port 기준
    outcomes: BTreeMap<String, Outcome>,
    // 망 단절 판별용 공개 호스트와 주소, 최근 연결 순
    controls: Vec<(String, SocketAddr)>,
    // 재확인 중인 호스트
    confirming: BTreeSet<String>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
enum Outcome {
    Open { addr: SocketAddr, since: Instant },
    Dropped { routes: Routes, since: Instant },
}
impl Outcome {
    fn is_fresh(&self, now: Instant) -> bool {
        let (since, lifetime) = match self {
            Self::Open { since, .. } => (*since, OPEN_LIFETIME),
            Self::Dropped { since, .. } => (*since, DROP_LIFETIME),
        };
        now.saturating_duration_since(since) < lifetime
    }
}
// 모든 주소가 시간 초과된 연결 시도
struct FailedDial {
    host: String,
    port: u16,
    addrs: Vec<SocketAddr>,
    routes: Routes,
    started: Instant,
}
// 요청 하나가 쓰는 연결 기억, 답 없이 끝나면 지움
pub(super) struct PinHold {
    dialer: &'static Dialer,
    key: String,
    held: Instant,
    is_answered: bool,
}
impl PinHold {
    pub(super) fn keep_pin(mut self) {
        self.is_answered = true;
    }
}
impl Drop for PinHold {
    fn drop(&mut self) {
        if self.is_answered {
            return;
        }
        let mut memory = self.dialer.lock_memory();
        let known = memory.outcomes.get(&self.key);
        if matches!(known, Some(Outcome::Open { since, .. }) if *since <= self.held) {
            memory.outcomes.remove(&self.key);
        }
    }
}

// 1. Dialer -------------------------------------------------------------------
impl Dialer {
    const fn new() -> Self {
        Self {
            memory: Mutex::new(DialMemory {
                outcomes: BTreeMap::new(),
                controls: Vec::new(),
                confirming: BTreeSet::new(),
            }),
        }
    }
    // 요청을 보낼 주소 하나, loopback은 확인 없이 그대로
    pub(super) fn choose_address(
        &'static self,
        url: &str,
        parts: &UrlParts,
        addrs: Vec<SocketAddr>,
        redial: bool,
    ) -> Result<Vec<SocketAddr>, String> {
        if addrs.iter().all(|addr| addr.ip().is_loopback()) {
            return Ok(addrs);
        }
        let known = self.recall(&parts.host, parts.port, Instant::now());
        if let Some(Outcome::Open { addr, .. }) = known
            && addrs.contains(&addr)
        {
            return Ok(vec![addr]);
        }
        let answered = self
            .connect_host(&parts.host, parts.port, &addrs, redial)
            .and_then(|stream| stream.peer_addr().map_err(|error| error.to_string()));
        answered
            .map(|addr| vec![addr])
            .map_err(|detail| classify_detail(url, &detail, true))
    }
    pub(super) fn hold_pin(&'static self, parts: &UrlParts) -> PinHold {
        PinHold {
            dialer: self,
            key: format!("{}:{}", parts.host, parts.port),
            held: Instant::now(),
            is_answered: false,
        }
    }
    // redial은 기억된 차단을 무시
    pub(super) fn connect_host(
        &'static self,
        host: &str,
        port: u16,
        addrs: &[SocketAddr],
        redial: bool,
    ) -> Result<TcpStream, String> {
        // 1) 같은 주소와 같은 망의 기억된 차단
        let started = Instant::now();
        let routes = find_routes(addrs);
        if !redial
            && let Some(Outcome::Dropped {
                routes: failed,
                since,
            }) = self.recall(host, port, started)
            && routes
                .iter()
                .all(|(addr, local)| failed.get(addr) == Some(local))
        {
            let age = since.elapsed();
            return Err(format!(
                "{HOST_DROPPED} {} s ago; not tried again for {} s unless timeoutMs is above the default, use another source",
                age.as_secs(),
                DROP_LIFETIME.saturating_sub(age).as_secs()
            ));
        }

        // 2) 주소 경주
        let addrs = mix_families(addrs);
        let failures = match race_addresses(&addrs[..addrs.len().min(RACE_WIDTH)]) {
            Ok((addr, stream)) => {
                self.note_open(host, port, addr);
                return Ok(stream);
            }
            Err(failures) => failures,
        };

        // 3) 차단이 아닌 실패
        let refusal = failures
            .iter()
            .find(|error| error.kind() == io::ErrorKind::ConnectionRefused);
        if let Some(refusal) = refusal {
            return Err(refusal.to_string());
        }
        let is_dropped = failures
            .iter()
            .any(|error| error.kind() == io::ErrorKind::TimedOut);
        if !is_dropped {
            let reason = failures.first().map(io::Error::to_string);
            return Err(reason.unwrap_or_else(|| "host not found".to_string()));
        }

        // 4) 기억 여부는 뒤에서 확인
        self.start_confirmation(FailedDial {
            host: host.to_string(),
            port,
            addrs,
            routes,
            started,
        });
        Err(HOST_DROPPED.to_string())
    }
    // 호스트마다 한 번에 하나
    fn start_confirmation(&'static self, dial: FailedDial) {
        let host = dial.host.clone();
        if !self.lock_memory().confirming.insert(host.clone()) {
            return;
        }
        let confirmation = thread::Builder::new()
            .name("web-dial-confirm".to_string())
            .spawn(move || {
                self.confirm_drop(&dial);
                self.lock_memory().confirming.remove(&dial.host);
            });
        if let Err(error) = confirmation {
            eprintln!("[rust-fs-mcp] unreachable host not confirmed: {error}");
            self.lock_memory().confirming.remove(&host);
        }
    }
    fn confirm_drop(&self, dial: &FailedDial) {
        // 1) 다른 호스트의 응답
        let controls: Vec<SocketAddr> = self
            .lock_memory()
            .controls
            .iter()
            .filter(|(host, _)| *host != dial.host)
            .map(|(_, addr)| *addr)
            .filter(|addr| dial.addrs.iter().all(|failed| failed.ip() != addr.ip()))
            .collect();
        if race_addresses(&controls).is_err() {
            return;
        }

        // 2) 경주에서 빠졌던 주소까지 다시 연결
        let mut failures = Vec::new();
        for batch in dial.addrs.chunks(RACE_WIDTH) {
            match race_addresses(batch) {
                Ok((addr, _)) => return self.note_open(&dial.host, dial.port, addr),
                Err(reasons) => failures.extend(reasons),
            }
        }
        let is_dropped = failures
            .iter()
            .any(|error| error.kind() == io::ErrorKind::TimedOut);
        let is_unreachable = failures.iter().all(|error| {
            matches!(
                error.kind(),
                io::ErrorKind::TimedOut
                    | io::ErrorKind::NetworkUnreachable
                    | io::ErrorKind::HostUnreachable
                    | io::ErrorKind::AddrNotAvailable
            )
        });
        if !is_dropped || !is_unreachable {
            return;
        }

        // 3) 그동안 끊기거나 바뀐 망
        if race_addresses(&controls).is_ok() && find_routes(&dial.addrs) == dial.routes {
            self.note_drop(dial);
        }
    }
    fn recall(&self, host: &str, port: u16, now: Instant) -> Option<Outcome> {
        let memory = self.lock_memory();
        let known = memory.outcomes.get(&format!("{host}:{port}")).cloned();
        known.filter(|outcome| outcome.is_fresh(now))
    }
    fn note_open(&self, host: &str, port: u16, addr: SocketAddr) {
        let since = Instant::now();
        let mut memory = self.lock_memory();
        memory.outcomes.retain(|_, known| known.is_fresh(since));
        memory
            .outcomes
            .insert(format!("{host}:{port}"), Outcome::Open { addr, since });
        if is_public_ip(&addr.ip()) {
            memory.controls.retain(|(control, _)| control != host);
            memory.controls.insert(0, (host.to_string(), addr));
            memory.controls.truncate(MAX_CONTROLS);
        }
    }
    fn note_drop(&self, dial: &FailedDial) {
        let since = Instant::now();
        let key = format!("{}:{}", dial.host, dial.port);
        let mut memory = self.lock_memory();

        // 시도가 시작된 뒤의 연결이 우선
        let known = memory.outcomes.get(&key);
        if matches!(known, Some(Outcome::Open { since, .. }) if *since >= dial.started) {
            return;
        }
        memory.outcomes.retain(|_, known| known.is_fresh(since));
        let routes = dial.routes.clone();
        memory
            .outcomes
            .insert(key, Outcome::Dropped { routes, since });
    }
    fn lock_memory(&self) -> MutexGuard<'_, DialMemory> {
        self.memory.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// 2. Address race -------------------------------------------------------------
// UDP connect는 패킷 없이 경로만 정함
fn find_routes(addrs: &[SocketAddr]) -> Routes {
    let mut routes = Routes::new();
    for &addr in addrs {
        let any_local = if addr.is_ipv4() {
            IpAddr::from(Ipv4Addr::UNSPECIFIED)
        } else {
            IpAddr::from(Ipv6Addr::UNSPECIFIED)
        };
        let local = UdpSocket::bind((any_local, 0)).and_then(|socket| {
            socket.connect(addr)?;
            socket.local_addr()
        });
        routes.insert(addr, local.ok().map(|local| local.ip()));
    }
    routes
}
// 첫 주소의 계열부터 IPv4와 IPv6를 번갈아
fn mix_families(addrs: &[SocketAddr]) -> Vec<SocketAddr> {
    let leads_with_ipv4 = addrs.first().is_some_and(SocketAddr::is_ipv4);
    let (leading, other): (Vec<SocketAddr>, Vec<SocketAddr>) = addrs
        .iter()
        .partition(|addr| addr.is_ipv4() == leads_with_ipv4);
    let mut mixed = Vec::with_capacity(addrs.len());
    for index in 0..leading.len().max(other.len()) {
        mixed.extend(leading.get(index));
        mixed.extend(other.get(index));
    }
    mixed
}
// 먼저 연결된 주소, 모두 실패하면 주소별 사유
fn race_addresses(addrs: &[SocketAddr]) -> Result<(SocketAddr, TcpStream), Vec<io::Error>> {
    let (sender, inbox) = mpsc::channel();
    let mut waiting = addrs.iter().copied();
    let mut failures = Vec::new();
    let mut running = 0usize;
    loop {
        // 1) 다음 주소 시작
        if let Some(addr) = waiting.next() {
            let sender = sender.clone();
            let started = thread::Builder::new()
                .name("web-dial".to_string())
                .spawn(move || {
                    // 경주가 끝난 뒤의 연결은 버림
                    let _ = sender.send((addr, TcpStream::connect_timeout(&addr, CONNECT_LIMIT)));
                });
            match started {
                Ok(_) => running += 1,
                Err(error) => failures.push(error),
            }
        }
        if running == 0 && waiting.len() == 0 {
            return Err(failures);
        }

        // 2) 결과나 다음 차례까지 대기
        let patience = if waiting.len() == 0 {
            2 * CONNECT_LIMIT
        } else {
            STAGGER
        };
        match inbox.recv_timeout(patience) {
            Ok((addr, Ok(stream))) => return Ok((addr, stream)),
            Ok((_, Err(error))) => {
                running -= 1;
                failures.push(error);
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::http::{FetchOptions, http_fetch, parse_url};
    use super::*;
    use std::net::TcpListener;

    // 답이 오지 않는 문서용 주소 (RFC 5737)
    fn silent_address() -> SocketAddr {
        SocketAddr::from(([192, 0, 2, 1], 80))
    }
    fn open_listener() -> (TcpListener, SocketAddr) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        (listener, addr)
    }
    fn failed_dial(host: &str, addrs: &[SocketAddr]) -> FailedDial {
        FailedDial {
            host: host.to_string(),
            port: 443,
            addrs: addrs.to_vec(),
            routes: find_routes(addrs),
            started: Instant::now(),
        }
    }
    fn add_control(dialer: &Dialer, host: &str, addr: SocketAddr) {
        let control = (host.to_string(), addr);
        dialer.lock_memory().controls.push(control);
    }
    fn await_confirmation(dialer: &Dialer) {
        let limit = Instant::now() + Duration::from_secs(20);
        while !dialer.lock_memory().confirming.is_empty() {
            assert!(Instant::now() < limit, "confirmation never ended");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn dropped_host_ends_at_the_connect_limit() {
        static DIAL: Dialer = Dialer::new();
        let started = Instant::now();
        let addrs = [silent_address(), silent_address()];
        let error = DIAL
            .connect_host("limit.test", 80, &addrs, false)
            .unwrap_err();
        assert_eq!(error, HOST_DROPPED);
        assert!(started.elapsed() >= CONNECT_LIMIT);
        assert!(started.elapsed() < Duration::from_secs(4));
    }
    #[test]
    fn second_address_answers_after_a_dropped_one() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, answering) = open_listener();
        let url = "http://second.test/";
        let parts = parse_url(url).unwrap();
        let started = Instant::now();
        let addrs = vec![silent_address(), answering];
        let chosen = DIAL.choose_address(url, &parts, addrs, false);
        assert_eq!(chosen, Ok(vec![answering]));
        assert!(started.elapsed() < Duration::from_secs(2));

        // 연결된 주소는 기억하되 loopback은 대조 주소가 아님
        let known = DIAL.recall("second.test", 80, Instant::now());
        assert!(matches!(known, Some(Outcome::Open { addr, .. }) if addr == answering));
        assert!(DIAL.lock_memory().controls.is_empty());
    }
    #[test]
    fn second_timeout_is_remembered_until_it_expires() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, control) = open_listener();
        add_control(&DIAL, "control.test", control);
        let dial = || DIAL.connect_host("drop.test", 443, &[silent_address()], false);

        // 1) 첫 실패는 확인을 기다리지 않음
        let started = Instant::now();
        assert_eq!(dial().unwrap_err(), HOST_DROPPED);
        assert!(started.elapsed() < Duration::from_secs(4));
        assert_eq!(DIAL.recall("drop.test", 443, Instant::now()), None);

        // 2) 두 번째 시간 초과 뒤 즉시 실패
        await_confirmation(&DIAL);
        let started = Instant::now();
        let error = dial().unwrap_err();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(error.starts_with(HOST_DROPPED), "{error}");
        assert!(error.contains("s ago; not tried again for "), "{error}");

        // 3) 같은 호스트의 다른 포트와 만료 뒤
        let now = Instant::now();
        let expiry = now + Duration::from_secs(300);
        assert!(DIAL.recall("drop.test", 443, now).is_some());
        assert_eq!(DIAL.recall("drop.test", 80, now), None);
        assert_eq!(DIAL.recall("drop.test", 443, expiry), None);
    }
    #[test]
    fn outage_marks_no_host() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, answering) = open_listener();

        // 1) 답한 적이 있는 곳이 실패한 호스트뿐
        add_control(&DIAL, "outage.test", answering);
        let addrs = [silent_address()];
        let error = DIAL.connect_host("outage.test", 443, &addrs, false);
        assert_eq!(error.unwrap_err(), HOST_DROPPED);
        await_confirmation(&DIAL);
        assert_eq!(DIAL.recall("outage.test", 443, Instant::now()), None);

        // 2) 재확인 전에 끝난 단절
        let control_listener = TcpListener::bind("127.0.0.2:0").unwrap();
        add_control(
            &DIAL,
            "control.test",
            control_listener.local_addr().unwrap(),
        );
        DIAL.start_confirmation(failed_dial("blip.test", &[answering]));
        await_confirmation(&DIAL);
        let known = DIAL.recall("blip.test", 443, Instant::now());
        assert!(matches!(known, Some(Outcome::Open { addr, .. }) if addr == answering));
    }
    #[test]
    fn changed_address_or_network_is_dialed_again() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, answering) = open_listener();
        let silent = [silent_address()];

        // 1) DNS가 새 주소를 줌
        DIAL.note_drop(&failed_dial("moved.test", &silent));
        let addrs = [silent_address(), answering];
        let moved = DIAL.connect_host("moved.test", 443, &addrs, false);
        assert_eq!(moved.unwrap().peer_addr().unwrap(), answering);

        // 2) 로컬 발신 주소가 바뀜
        let mut dial = failed_dial("network.test", &silent);
        let other_local = IpAddr::from([192, 0, 2, 77]);
        dial.routes.insert(silent_address(), Some(other_local));
        DIAL.note_drop(&dial);
        let error = DIAL.connect_host("network.test", 443, &silent, false);
        assert_eq!(error.unwrap_err(), HOST_DROPPED);
    }
    #[test]
    fn late_failure_keeps_a_newer_connection() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, answering) = open_listener();
        let earlier = failed_dial("race.test", &[silent_address()]);
        DIAL.note_open("race.test", 443, answering);
        DIAL.note_drop(&earlier);
        let known = DIAL.recall("race.test", 443, Instant::now());
        assert!(matches!(known, Some(Outcome::Open { .. })), "{known:?}");

        // 연결보다 늦게 시작한 실패
        thread::sleep(Duration::from_millis(20));
        DIAL.note_drop(&failed_dial("race.test", &[silent_address()]));
        let known = DIAL.recall("race.test", 443, Instant::now());
        assert!(matches!(known, Some(Outcome::Dropped { .. })), "{known:?}");
    }
    #[test]
    fn unanswered_request_forgets_the_address() {
        // 연결은 받고 답하지 않는 서버
        let (_listener, stalled) = open_listener();
        let url = format!("http://{stalled}/");
        let parts = parse_url(&url).unwrap();
        let recall = || DIALER.recall(&parts.host, parts.port, Instant::now());
        DIALER.note_open(&parts.host, parts.port, stalled);
        DIALER.hold_pin(&parts).keep_pin();
        assert!(recall().is_some());

        let opts = FetchOptions {
            timeout_ms: 300,
            ..FetchOptions::default()
        };
        assert!(http_fetch(&url, &opts, false).is_err());
        let limit = Instant::now() + Duration::from_secs(5);
        while recall().is_some() {
            assert!(Instant::now() < limit, "address still remembered");
            thread::sleep(Duration::from_millis(20));
        }
    }
    #[test]
    fn redial_ignores_the_remembered_drop() {
        static DIAL: Dialer = Dialer::new();
        let (_listener, answering) = open_listener();
        DIAL.note_drop(&failed_dial("again.test", &[answering]));
        let dial = |redial| DIAL.connect_host("again.test", 443, &[answering], redial);
        let error = dial(false).unwrap_err();
        assert!(
            error.contains("unless timeoutMs is above the default"),
            "{error}"
        );
        assert!(dial(true).is_ok());
        assert!(dial(false).is_ok());
    }
    #[test]
    fn race_takes_both_address_families() {
        let ipv4 = [silent_address(); 8];
        let ipv6 = SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1], 80));
        let mixed = mix_families(&[&ipv4[..], &[ipv6]].concat());
        assert_eq!(mixed.len(), 9);
        assert!(mixed[..RACE_WIDTH].contains(&ipv6));
    }
    #[test]
    fn refused_port_is_not_remembered() {
        static DIAL: Dialer = Dialer::new();
        let (listener, closed) = open_listener();
        drop(listener);
        let addrs = [closed, silent_address()];
        let error = DIAL
            .connect_host("refused.test", 80, &addrs, false)
            .unwrap_err();
        assert!(!error.contains(HOST_DROPPED), "{error}");
        assert!(DIAL.lock_memory().confirming.is_empty());
        assert_eq!(DIAL.recall("refused.test", 80, Instant::now()), None);
    }
}

//! budget.rs
//! core::call::budget
//!
//! One time budget per tool call: a fixed deadline plus the cancel flag of the request the thread serves.
//! Every wait of a call asks the same budget how long it may block, so all steps end together.
//! CallTurn runs calls one at a time; BudgetedStream is a non-blocking TCP stream whose reads and writes follow the budget.
//!

use super::cancel::current_cancel_flag;
use std::fmt;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

// 취소 확인 주기
const CANCEL_POLL: Duration = Duration::from_millis(50);
// Instant 덧셈 넘침 방지
const MAX_LIMIT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

// 1. Call budget --------------------------------------------------------------
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BudgetEnd {
    TimedOut,
    Cancelled,
}
impl fmt::Display for BudgetEnd {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TimedOut => "timed out",
            Self::Cancelled => "the call was cancelled",
        })
    }
}
impl std::error::Error for BudgetEnd {}
// Interrupted 제외 (read_exact, write_all 자동 재시도)
impl From<BudgetEnd> for io::Error {
    fn from(end: BudgetEnd) -> Self {
        let kind = match end {
            BudgetEnd::TimedOut => ErrorKind::TimedOut,
            BudgetEnd::Cancelled => ErrorKind::ConnectionAborted,
        };
        io::Error::new(kind, end)
    }
}
#[derive(Clone, Debug)]
pub struct CallBudget {
    deadline: Instant,
    cancel: Option<Arc<AtomicBool>>,
}
impl CallBudget {
    // 현재 스레드 요청의 취소 플래그 포함
    pub fn start(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit.min(MAX_LIMIT),
            cancel: current_cancel_flag(),
        }
    }
    // 취소와 무관한 뒷정리용
    pub fn detached(limit: Duration) -> Self {
        Self {
            cancel: None,
            ..Self::start(limit)
        }
    }
    // 이른 기한 적용 (취소 공유)
    pub fn capped(&self, limit: Duration) -> Self {
        Self {
            deadline: self.deadline.min(Instant::now() + limit.min(MAX_LIMIT)),
            cancel: self.cancel.clone(),
        }
    }
    pub fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
    pub fn remaining(&self) -> Result<Duration, BudgetEnd> {
        if self.is_cancelled() {
            return Err(BudgetEnd::Cancelled);
        }
        let time_left = self.deadline.saturating_duration_since(Instant::now());
        if time_left.is_zero() {
            return Err(BudgetEnd::TimedOut);
        }
        Ok(time_left)
    }
    // 1회 대기 허용 시간 (취소 확인 주기 이내)
    pub fn next_wait(&self) -> Result<Duration, BudgetEnd> {
        let time_left = self.remaining()?;
        if self.cancel.is_none() {
            return Ok(time_left);
        }
        Ok(time_left.min(CANCEL_POLL))
    }
}

// 2. Serialized turn ----------------------------------------------------------
pub struct CallTurn {
    busy: Mutex<bool>,
    freed: Condvar,
}
impl CallTurn {
    pub const fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            freed: Condvar::new(),
        }
    }
    pub fn enter(&self, budget: &CallBudget) -> Result<TurnGuard<'_>, BudgetEnd> {
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        while *busy {
            // 알림 유실 대비 주기 재확인
            let wait = budget.next_wait()?.min(CANCEL_POLL);
            busy = self
                .freed
                .wait_timeout(busy, wait)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        budget.remaining()?;
        *busy = true;
        Ok(TurnGuard { turn: self })
    }
}
impl Default for CallTurn {
    fn default() -> Self {
        Self::new()
    }
}
pub struct TurnGuard<'a> {
    turn: &'a CallTurn,
}
impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self
            .turn
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *busy = false;
        self.turn.freed.notify_one();
    }
}

// 3. Budgeted TCP stream ------------------------------------------------------
#[derive(Debug)]
pub struct BudgetedStream {
    // 비차단 소켓 (Windows 수신 시간 초과 뒤 소켓 상태 불명)
    stream: TcpStream,
    budget: CallBudget,
}
impl BudgetedStream {
    // 이름 해석과 연결을 별도 스레드에서 기다려 둘 다 예산 안에 끝낸다
    pub fn connect(
        host: &str,
        port: u16,
        connect_limit: Duration,
        budget: &CallBudget,
    ) -> io::Result<Self> {
        // 1. 연결 스레드 (주소별 시도, 전체 시한)
        let connect_budget = budget.capped(connect_limit);
        let deadline = connect_budget.deadline;
        let (sender, receiver) = mpsc::channel();
        let host = host.to_string();
        let connect_first = move || -> io::Result<TcpStream> {
            let mut last_error =
                io::Error::new(ErrorKind::AddrNotAvailable, "host resolved to no address");
            for address in (host.as_str(), port).to_socket_addrs()? {
                let time_left = deadline.saturating_duration_since(Instant::now());
                if time_left.is_zero() {
                    return Err(BudgetEnd::TimedOut.into());
                }
                match TcpStream::connect_timeout(&address, time_left) {
                    Ok(connected) => return Ok(connected),
                    Err(error) => last_error = error,
                }
            }
            Err(last_error)
        };
        thread::Builder::new()
            .name("fs-mcp-connect".to_string())
            // 수신자 종료 시 소켓 닫힘
            .spawn(move || drop(sender.send(connect_first())))?;

        // 2. 연결 대기
        let stream = loop {
            match receiver.recv_timeout(connect_budget.next_wait()?) {
                Ok(connected) => break connected?,
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(io::Error::other("the connect thread stopped"));
                }
            }
        };
        stream.set_nodelay(true)?;
        stream.set_nonblocking(true)?;
        Ok(Self {
            stream,
            budget: budget.clone(),
        })
    }
    pub fn set_budget(&mut self, budget: CallBudget) {
        self.budget = budget;
    }
    // 예산과 무관한 1회 전송 (종료 인사용)
    pub fn send_once(&self, bytes: &[u8]) -> io::Result<usize> {
        (&self.stream).write(bytes)
    }
    pub fn shutdown(&self) -> io::Result<()> {
        self.stream.shutdown(Shutdown::Both)
    }
}
impl Read for BudgetedStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let wait = self.budget.next_wait()?;
            match self.stream.read(buffer) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    wait_ready(&self.stream, Readiness::Read, wait)?;
                }
                outcome => return outcome,
            }
        }
    }
}
impl Write for BudgetedStream {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        loop {
            let wait = self.budget.next_wait()?;
            match self.stream.write(bytes) {
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    wait_ready(&self.stream, Readiness::Write, wait)?;
                }
                outcome => return outcome,
            }
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

// 4. (내부) Socket readiness --------------------------------------------------
#[derive(Clone, Copy, Eq, PartialEq)]
enum Readiness {
    Read,
    Write,
}
// 준비 또는 시간 경과까지 대기 (판정은 호출부 재시도)
#[cfg(windows)]
fn wait_ready(stream: &TcpStream, readiness: Readiness, wait: Duration) -> io::Result<()> {
    use std::os::windows::io::{AsRawSocket, RawSocket};
    use std::ptr;

    #[repr(C)]
    struct SocketSet {
        count: u32,
        sockets: [RawSocket; 1],
    }
    #[repr(C)]
    struct TimeVal {
        seconds: i32,
        micros: i32,
    }
    // std 연결 시한과 같은 import
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn select(
            ignored: i32,
            readable: *mut SocketSet,
            writable: *mut SocketSet,
            failed: *mut SocketSet,
            timeout: *const TimeVal,
        ) -> i32;
    }

    let mut socket_set = SocketSet {
        count: 1,
        sockets: [stream.as_raw_socket()],
    };
    let set_pointer: *mut SocketSet = &mut socket_set;
    let (readable, writable) = match readiness {
        Readiness::Read => (set_pointer, ptr::null_mut()),
        Readiness::Write => (ptr::null_mut(), set_pointer),
    };
    let timeout = TimeVal {
        seconds: i32::try_from(wait.as_secs()).unwrap_or(i32::MAX),
        micros: wait.subsec_micros() as i32,
    };
    // SAFETY: 호출 동안 유효한 소켓과 지역 구조체, count 개까지만 읽고 쓰는 Winsock 계약
    let ready = unsafe { select(0, readable, writable, ptr::null_mut(), &timeout) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(unix)]
fn wait_ready(stream: &TcpStream, readiness: Readiness, wait: Duration) -> io::Result<()> {
    use std::os::fd::{AsRawFd, RawFd};

    #[repr(C)]
    struct PollEntry {
        socket: RawFd,
        wanted: i16,
        returned: i16,
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    type EntryCount = std::ffi::c_ulong;
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    type EntryCount = std::ffi::c_uint;
    unsafe extern "C" {
        fn poll(entries: *mut PollEntry, count: EntryCount, timeout_ms: i32) -> i32;
    }

    let mut entry = PollEntry {
        socket: stream.as_raw_fd(),
        wanted: match readiness {
            Readiness::Read => 0x1,
            Readiness::Write => 0x4,
        },
        returned: 0,
    };
    let timeout_ms = i32::try_from(wait.as_millis()).map_or(i32::MAX, |millis| millis.max(1));
    // SAFETY: 호출 동안 유효한 파일 설명자와 지역 구조체 1개
    let ready = unsafe { poll(&mut entry, 1, timeout_ms) };
    if ready >= 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == ErrorKind::Interrupted {
        return Ok(());
    }
    Err(error)
}
#[cfg(test)]
pub(crate) mod loopback;
#[cfg(test)]
pub(crate) mod stopwatch;
#[cfg(test)]
mod tests {
    use super::super::cancel::enter_cancel_scope;
    use super::stopwatch::Stopwatch;
    use super::*;
    use std::net::TcpListener;

    const TOLERANCE: Duration = Duration::from_millis(300);
    // 기한을 무시한 대기(60초)와 구분되는 상한
    const CEILING: Duration = Duration::from_secs(20);
    const WIDE: Duration = Duration::from_secs(60);

    #[test]
    fn ends_at_the_earlier_deadline_or_on_cancel() {
        let flag = Arc::new(AtomicBool::new(false));
        let scope = enter_cancel_scope(Some(Arc::clone(&flag)));
        let budget = CallBudget::start(Duration::from_secs(60));
        let detached = CallBudget::detached(Duration::MAX);
        drop(scope);
        assert!(budget.next_wait().unwrap() <= CANCEL_POLL);
        assert!(detached.next_wait().unwrap() > Duration::from_secs(3600));
        assert_eq!(
            budget.capped(Duration::ZERO).remaining(),
            Err(BudgetEnd::TimedOut)
        );
        assert!(budget.capped(Duration::MAX).remaining().unwrap() <= Duration::from_secs(60));
        flag.store(true, Ordering::Relaxed);
        assert_eq!(budget.next_wait(), Err(BudgetEnd::Cancelled));
        assert_eq!(
            budget.capped(Duration::ZERO).remaining(),
            Err(BudgetEnd::Cancelled)
        );
        assert!(detached.remaining().is_ok());
    }
    #[test]
    fn turn_wait_follows_the_waiting_calls_budget() {
        static TURN: CallTurn = CallTurn::new();
        let held = TURN.enter(&CallBudget::start(WIDE)).unwrap();
        let limit = Duration::from_millis(100);
        let watch = Stopwatch::start();
        let refused = TURN.enter(&CallBudget::start(limit));
        let lap = watch.stop();
        assert!(matches!(refused, Err(BudgetEnd::TimedOut)));
        assert!(lap.took >= limit, "{lap:?}");
        lap.check(lap.took, limit + TOLERANCE, CEILING);

        // 해제 직후 대기 호출 진입
        let waiter = thread::spawn(|| {
            let entered = TURN.enter(&CallBudget::start(WIDE));
            entered.is_ok()
        });
        thread::sleep(Duration::from_millis(50));
        let watch = Stopwatch::start();
        drop(held);
        assert!(waiter.join().unwrap());
        let lap = watch.stop();
        lap.check(lap.took, TOLERANCE, CEILING);
    }
    #[test]
    fn stream_read_ends_on_deadline_and_cancel_and_stays_usable() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let flag = Arc::new(AtomicBool::new(false));
        let scope = enter_cancel_scope(Some(Arc::clone(&flag)));
        let wide = CallBudget::start(WIDE);
        drop(scope);
        let mut client = BudgetedStream::connect("127.0.0.1", port, WIDE, &wide).unwrap();
        let (mut server, _) = listener.accept().unwrap();

        // 1. 무응답 기한
        let mut buffer = [0u8; 4];
        let limit = Duration::from_millis(200);
        let watch = Stopwatch::start();
        client.set_budget(wide.capped(limit));
        let error = client.read(&mut buffer).unwrap_err();
        let lap = watch.stop();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(lap.took >= limit, "{lap:?}");
        lap.check(lap.took, limit + TOLERANCE, CEILING);

        // 2. 기한 뒤 데이터 보존
        client.set_budget(wide.clone());
        server.write_all(b"late").unwrap();
        client.read_exact(&mut buffer).unwrap();
        assert_eq!(&buffer, b"late");

        // 3. 취소
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            let cancelled_at = Instant::now();
            flag.store(true, Ordering::Relaxed);
            cancelled_at
        });
        let watch = Stopwatch::start();
        let error = client.read_exact(&mut buffer).unwrap_err();
        let ended_at = Instant::now();
        let lap = watch.stop();
        assert_eq!(error.to_string(), "the call was cancelled");
        lap.check(ended_at - canceller.join().unwrap(), TOLERANCE, CEILING);
    }
    #[test]
    fn stream_write_ends_when_the_peer_stops_reading() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let wide = CallBudget::start(WIDE);
        let mut client = BudgetedStream::connect("127.0.0.1", port, WIDE, &wide).unwrap();
        let _peer = listener.accept().unwrap();
        let block = vec![b'x'; 1024 * 1024];
        let limit = Duration::from_millis(500);
        let watch = Stopwatch::start();
        client.set_budget(wide.capped(limit));
        let error = loop {
            if let Err(error) = client.write_all(&block) {
                break error;
            }
        };
        let lap = watch.stop();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(lap.took >= limit, "{lap:?}");
        lap.check(lap.took, limit + TOLERANCE, CEILING);
    }
}

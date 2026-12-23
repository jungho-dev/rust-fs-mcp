//! guard.rs
//! tools::sqlite::guard
//!
//! Per-call guard on one SQLite connection: an authorizer and a busy handler installed through the C API.
//! The authorizer sees parsed statements, so no spelling of the SQL text gets around it: it refuses values for
//! process-wide PRAGMAs and, with readOnly, the ATTACH that VACUUM runs on its output file.
//! The busy handler ends a lock wait at the call deadline, on cancel, or at the script's own PRAGMA busy_timeout.
//!

use rusqlite::{Connection, ffi};
use std::cell::Cell;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

// 연결이 아닌 프로세스 전역 값
const PROCESS_PRAGMAS: [&str; 4] = [
    "hard_heap_limit",
    "soft_heap_limit",
    "temp_store_directory",
    "data_store_directory",
];

#[derive(Clone, Copy)]
enum Refusal {
    Vacuum,
    ProcessPragma(&'static str),
}
pub(super) struct GuardState {
    deadline: Instant,
    cancel: Option<Arc<AtomicBool>>,
    read_only: bool,
    // 실행 단계 표시 (거짓 = 준비 단계)
    pub(super) stepping: Cell<bool>,
    refusal: Cell<Option<Refusal>>,
    // 스크립트의 PRAGMA busy_timeout
    busy_limit: Cell<Option<Duration>>,
    wait_started: Cell<Instant>,
}
impl GuardState {
    pub(super) fn new(deadline: Instant, cancel: Option<Arc<AtomicBool>>, read_only: bool) -> Self {
        Self {
            deadline,
            cancel,
            read_only,
            stepping: Cell::new(false),
            refusal: Cell::new(None),
            busy_limit: Cell::new(None),
            wait_started: Cell::new(Instant::now()),
        }
    }
    pub(super) fn is_cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
    }
    pub(super) fn is_stopped(&self) -> bool {
        self.is_cancelled() || Instant::now() >= self.deadline
    }
    // 마지막 거부 사유 (읽으면 비움)
    pub(super) fn take_refusal(&self, statement_no: usize) -> Option<String> {
        self.refusal.take().map(|refusal| match refusal {
            Refusal::Vacuum => format!(
                "SQLite statement {statement_no} runs VACUUM, which writes a file, but readOnly:true allows no file writes"
            ),
            Refusal::ProcessPragma(name) => format!(
                "SQLite statement {statement_no} sets PRAGMA {name}, which changes every later call of this server process; only the form without a value is allowed"
            ),
        })
    }
}
// 필드 순서 = drop 순서 (연결이 먼저 닫힘)
pub(super) struct GuardedConnection {
    conn: Connection,
    state: Rc<GuardState>,
}
impl GuardedConnection {
    pub(super) fn new(conn: Connection, state: GuardState) -> rusqlite::Result<Self> {
        let state = Rc::new(state);
        // SAFETY: 포인터 대상은 Rc 할당이라 이동하지 않고, 같은 구조체의 연결보다 늦게 해제된다
        let code = unsafe {
            ffi::sqlite3_set_authorizer(
                conn.handle(),
                Some(authorize_action),
                Rc::as_ptr(&state).cast_mut().cast::<c_void>(),
            )
        };
        if code != ffi::SQLITE_OK {
            return Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None));
        }
        let guarded = Self { conn, state };
        guarded.install_busy_handler()?;
        Ok(guarded)
    }
    pub(super) fn conn(&self) -> &Connection {
        &self.conn
    }
    pub(super) fn state(&self) -> &GuardState {
        &self.state
    }
    // PRAGMA busy_timeout 은 준비 단계에서 핸들러를 교체함
    pub(super) fn install_busy_handler(&self) -> rusqlite::Result<()> {
        // SAFETY: new 와 같은 포인터 수명
        let code = unsafe {
            ffi::sqlite3_busy_handler(
                self.conn.handle(),
                Some(wait_for_lock),
                Rc::as_ptr(&self.state).cast_mut().cast::<c_void>(),
            )
        };
        if code == ffi::SQLITE_OK {
            Ok(())
        } else {
            Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
        }
    }
}

// 1. SQLite callbacks ---------------------------------------------------------
unsafe extern "C" fn authorize_action(
    state: *mut c_void,
    action: c_int,
    first: *const c_char,
    second: *const c_char,
    _database: *const c_char,
    _trigger: *const c_char,
) -> c_int {
    // SAFETY: GuardedConnection 이 등록한 GuardState 포인터, 공유 참조만 사용
    let state = unsafe { &*state.cast::<GuardState>() };

    // 1. 실행 중 ATTACH = VACUUM 출력 파일
    if action == ffi::SQLITE_ATTACH && state.read_only && state.stepping.get() {
        state.refusal.set(Some(Refusal::Vacuum));
        return ffi::SQLITE_DENY;
    }
    if action != ffi::SQLITE_PRAGMA || first.is_null() || second.is_null() {
        return ffi::SQLITE_OK;
    }

    // 2. 프로세스 전역 PRAGMA 값
    // SAFETY: SQLite 가 호출 동안 유지하는 NUL 종료 문자열
    let (name, setting) = unsafe { (CStr::from_ptr(first), CStr::from_ptr(second)) };
    let shared = PROCESS_PRAGMAS
        .iter()
        .find(|pragma| name.to_bytes().eq_ignore_ascii_case(pragma.as_bytes()));
    if let Some(pragma) = shared {
        state.refusal.set(Some(Refusal::ProcessPragma(pragma)));
        return ffi::SQLITE_DENY;
    }

    // 3. 스크립트 잠금 대기 상한
    if name.to_bytes().eq_ignore_ascii_case(b"busy_timeout")
        && let Ok(limit_ms) = setting.to_string_lossy().trim().parse::<i64>()
    {
        let limit_ms = u64::try_from(limit_ms).unwrap_or(0);
        state.busy_limit.set(Some(Duration::from_millis(limit_ms)));
    }
    ffi::SQLITE_OK
}
unsafe extern "C" fn wait_for_lock(state: *mut c_void, attempt: c_int) -> c_int {
    // SAFETY: authorize_action 과 같은 포인터
    let state = unsafe { &*state.cast::<GuardState>() };

    // 1. 대기 종료 시각
    let now = Instant::now();
    if attempt == 0 {
        state.wait_started.set(now);
    }
    let wait_end = state
        .busy_limit
        .get()
        .and_then(|limit| state.wait_started.get().checked_add(limit))
        .map_or(state.deadline, |end| end.min(state.deadline));
    let left = wait_end.saturating_duration_since(now);
    if left.is_zero() || state.is_cancelled() {
        return 0;
    }

    // 2. 재시도 간격 (1~32 ms)
    thread::sleep(left.min(Duration::from_millis(1 << attempt.clamp(0, 5))));
    1
}

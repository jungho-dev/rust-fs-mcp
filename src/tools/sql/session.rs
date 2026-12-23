//! session.rs
//! tools::sql::session
//!
//! One MySQL connection per server process: statements run one at a time inside a READ ONLY transaction,
//! an idle connection is reused for a short window and then closed by a reaper thread, and a connection
//! that timed out, broke, or returned a truncated result is dropped instead of reused.
//! One call budget covers the wait for the turn, the connect, and every statement of a call.
//! The server-side time limit is set just under it; a call that still ends on timeout or cancel sends KILL QUERY,
//! from its own thread, so the call waits only briefly for the confirmation and a slow KILL still reaches the server.
//!

use crate::core::call::budget::{BudgetEnd, CallBudget, CallTurn};
use crate::core::settings::MysqlSettings;
use crate::core::sql::password::resolve_password;
use crate::core::sql::{ConnectOptions, Connection, MysqlError, RowLimits, StatementOutcome};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::thread;
use std::time::{Duration, Instant};

// 유휴 연결 유지 시간
const IDLE_CLOSE: Duration = Duration::from_secs(60);
// 서버 제한을 호출 기한보다 앞당기는 폭 (서버 중단 응답 수신)
const SERVER_STOP_LEAD_MS: u64 = 100;
// KILL QUERY 자체 시한 (호출이 끝난 뒤에도 계속)
const KILL_LIMIT: Duration = Duration::from_secs(5);
// KILL QUERY 확인 대기: 시간 초과는 응답 대기 중, 취소는 대기자 없음
const TIMEOUT_KILL_WAIT: Duration = Duration::from_millis(250);
const CANCEL_KILL_WAIT: Duration = Duration::from_millis(500);
// ER_QUERY_TIMEOUT (MySQL), ER_STATEMENT_TIMEOUT (MariaDB)
const SERVER_TIMEOUT_CODES: [u16; 2] = [3024, 1969];
// 렉서 전제를 깨는 sql_mode (백슬래시 이스케이프, 큰따옴표 문자열)
const LEXER_BREAKING_MODES: [&str; 8] = [
    "NO_BACKSLASH_ESCAPES",
    "ANSI_QUOTES",
    "ANSI",
    "DB2",
    "MAXDB",
    "MSSQL",
    "ORACLE",
    "POSTGRESQL",
];
const MODE_LIMITS: RowLimits = RowLimits {
    max_rows: 1,
    max_bytes: 64 * 1024,
};
const NO_LIMITS: RowLimits = RowLimits {
    max_rows: 0,
    max_bytes: 0,
};

struct IdleSession {
    connection: Connection,
    parked_at: Instant,
    // 세션에 적용된 서버 제한
    limit_ms: u64,
}
pub(super) struct QueryRun {
    pub(super) outcome: StatementOutcome,
    pub(super) elapsed: Duration,
}
static QUERY_TURN: CallTurn = CallTurn::new();
static IDLE_SESSION: Mutex<Option<IdleSession>> = Mutex::new(None);
static REAPER_RUNNING: AtomicBool = AtomicBool::new(false);

// 1. Read-only run ------------------------------------------------------------
pub(super) fn run_read_only(
    config: &MysqlSettings,
    sql: &str,
    limits: &RowLimits,
    timeout_ms: u64,
) -> Result<QueryRun, String> {
    // 1. 호출 예산과 직렬 실행 차례
    let budget = CallBudget::start(Duration::from_millis(timeout_ms));
    let describe_unsent = |detail: String| match budget.remaining() {
        Err(BudgetEnd::TimedOut) => format!(
            "The call reached timeout_ms {timeout_ms} before the statement was sent: {detail}"
        ),
        _ => detail,
    };
    let turn = QUERY_TURN
        .enter(&budget)
        .map_err(|end| describe_unsent(format!("waiting for the previous query, {end}")))?;
    let parked = IDLE_SESSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .filter(|idle| idle.connection.is_reusable() && idle.parked_at.elapsed() < IDLE_CLOSE);
    let was_parked = parked.is_some();
    let mut session = match parked {
        Some(mut idle) => {
            idle.connection.set_budget(budget.clone());
            idle
        }
        None => open_session(config, &budget).map_err(describe_unsent)?,
    };

    // 2. 읽기 전용 트랜잭션 (끊긴 유휴 연결은 1회 재연결)
    let mut begun = begin_read_only(&mut session, timeout_ms);
    if begun.is_err() && was_parked {
        session = open_session(config, &budget).map_err(describe_unsent)?;
        begun = begin_read_only(&mut session, timeout_ms);
    }
    begun.map_err(|error| {
        describe_unsent(format!(
            "Failed to start the read-only transaction: {error}"
        ))
    })?;

    // 3. 문장 실행
    let started = Instant::now();
    let ran = session.connection.run_statement(sql, limits);
    let elapsed = started.elapsed();

    // 4. 롤백 후 재사용 대기
    let mut was_killed = false;
    if session.connection.is_reusable()
        && session
            .connection
            .run_statement("ROLLBACK", &NO_LIMITS)
            .is_ok()
        && session.connection.is_reusable()
    {
        session.parked_at = Instant::now();
        *IDLE_SESSION.lock().unwrap_or_else(PoisonError::into_inner) = Some(session);
        start_idle_reaper();
    } else if let (Err(MysqlError::Io(_)), Err(end)) = (&ran, budget.remaining()) {
        // 서버 잔존 문장 중단 (다음 호출 먼저 통과)
        let connection_id = session.connection.connection_id();
        drop(session);
        drop(turn);
        let kill_wait = match end {
            BudgetEnd::TimedOut => TIMEOUT_KILL_WAIT,
            BudgetEnd::Cancelled => CANCEL_KILL_WAIT,
        };
        was_killed = kill_running_query(config, connection_id, kill_wait);
    }
    match ran {
        Ok(outcome) => Ok(QueryRun { outcome, elapsed }),
        Err(error) if error.is_timeout() && was_killed => Err(format!(
            "The statement ran past {timeout_ms} ms and was cancelled; narrow it (indexed WHERE, smaller LIMIT) before retrying"
        )),
        Err(error) if error.is_timeout() => Err(format!(
            "The statement ran past {timeout_ms} ms and the cancel request was not confirmed, so it may still be running on the server; do not retry until it has ended"
        )),
        Err(MysqlError::Server { code, .. }) if SERVER_TIMEOUT_CODES.contains(&code) => {
            Err(format!(
                "The statement ran past {timeout_ms} ms and the server stopped it; narrow it (indexed WHERE, smaller LIMIT) before retrying"
            ))
        }
        Err(MysqlError::Server {
            code,
            sql_state,
            message,
        }) => Err(format!("MySQL error {code} ({sql_state}): {message}")),
        Err(error) => Err(format!("MySQL query failed: {error}")),
    }
}

// 2. Session setup ------------------------------------------------------------
fn open_session(config: &MysqlSettings, budget: &CallBudget) -> Result<IdleSession, String> {
    let options = ConnectOptions {
        host: config.host.clone(),
        port: config.port,
        user: config.user.clone(),
        password: resolve_password(&config.password)?,
        database: config.database.clone(),
        connect_timeout: Duration::from_millis(config.connect_timeout_ms),
        budget: budget.clone(),
    };
    let mut connection = Connection::connect(&options).map_err(|error| match error {
        MysqlError::Server {
            code,
            sql_state,
            message,
        } => format!("MySQL connect failed: error {code} ({sql_state}): {message}"),
        other => format!("MySQL connect failed: {other}"),
    })?;

    // 게이트 렉서 전제 sql_mode 고정
    let modes = match connection.run_statement("SELECT @@SESSION.sql_mode", &MODE_LIMITS) {
        Ok(StatementOutcome::Rows(result)) => result
            .rows
            .first()
            .and_then(|row| row.first().cloned().flatten())
            .map(|cell| String::from_utf8_lossy(&cell).into_owned())
            .unwrap_or_default(),
        Ok(StatementOutcome::Done(_)) => String::new(),
        Err(error) => return Err(format!("MySQL session setup failed: {error}")),
    };
    let kept: Vec<&str> = modes
        .split(',')
        .filter(|mode| !mode.is_empty() && !LEXER_BREAKING_MODES.contains(mode))
        .collect();
    if kept.len() != modes.split(',').filter(|mode| !mode.is_empty()).count() {
        let is_plain = kept.iter().all(|mode| {
            mode.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        let fixed_mode = format!("SET SESSION sql_mode = '{}'", kept.join(","));
        if !is_plain || connection.run_statement(&fixed_mode, &NO_LIMITS).is_err() {
            return Err(
                "MySQL session setup failed: the server sql_mode changes quoting rules and could not be reset for this session"
                    .to_string(),
            );
        }
    }
    // 서버 제한 미적용 표시
    Ok(IdleSession {
        connection,
        parked_at: Instant::now(),
        limit_ms: 0,
    })
}
fn begin_read_only(session: &mut IdleSession, timeout_ms: u64) -> Result<(), MysqlError> {
    // 1. 서버 실행 시간 제한 (MySQL, 실패 시 MariaDB 변수)
    if session.limit_ms != timeout_ms {
        let server_ms = timeout_ms - (timeout_ms / 10).min(SERVER_STOP_LEAD_MS);
        let mysql_limit = format!("SET SESSION MAX_EXECUTION_TIME = {server_ms}");
        match session.connection.run_statement(&mysql_limit, &NO_LIMITS) {
            Ok(_) => {}
            Err(MysqlError::Server { .. }) => {
                let (seconds, millis) = (server_ms / 1_000, server_ms % 1_000);
                let mariadb_limit =
                    format!("SET SESSION max_statement_time = {seconds}.{millis:03}");
                match session.connection.run_statement(&mariadb_limit, &NO_LIMITS) {
                    Ok(_) | Err(MysqlError::Server { .. }) => {}
                    Err(error) => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
        session.limit_ms = timeout_ms;
    }

    // 2. 쓰기 차단 트랜잭션
    session
        .connection
        .run_statement("START TRANSACTION READ ONLY", &NO_LIMITS)
        .map(drop)
}

// 3. Running query kill -------------------------------------------------------
// 대기 안에 서버가 확인한 경우만 true
fn kill_running_query(config: &MysqlSettings, connection_id: u32, wait: Duration) -> bool {
    let Ok(password) = resolve_password(&config.password) else {
        return false;
    };
    let options = ConnectOptions {
        host: config.host.clone(),
        port: config.port,
        user: config.user.clone(),
        password,
        database: None,
        connect_timeout: KILL_LIMIT,
        budget: CallBudget::detached(KILL_LIMIT),
    };
    let (sender, receiver) = mpsc::channel();
    let spawned = thread::Builder::new()
        .name("fs-mcp-sql-kill".to_string())
        .spawn(move || {
            let was_killed = Connection::connect(&options).is_ok_and(|mut killer| {
                killer
                    .run_statement(&format!("KILL QUERY {connection_id}"), &NO_LIMITS)
                    .is_ok()
            });
            // 수신자 종료 = 호출이 먼저 끝남
            let _ = sender.send(was_killed);
        });
    spawned.is_ok() && receiver.recv_timeout(wait).unwrap_or(false)
}

// 4. Idle connection lifetime -------------------------------------------------
fn start_idle_reaper() {
    if REAPER_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("fs-mcp-sql-idle".to_string())
        .spawn(|| {
            let mut wait = IDLE_CLOSE;
            loop {
                thread::sleep(wait);
                let mut slot = IDLE_SESSION.lock().unwrap_or_else(PoisonError::into_inner);
                let idle_for = slot.as_ref().map(|idle| idle.parked_at.elapsed());
                match idle_for {
                    // 남은 유휴 시간만큼 재대기
                    Some(idle_for) if idle_for < IDLE_CLOSE => wait = IDLE_CLOSE - idle_for,
                    _ => {
                        // 만료 연결 종료 (잠금 안에서 표시 해제)
                        drop(slot.take());
                        REAPER_RUNNING.store(false, Ordering::Release);
                        return;
                    }
                }
            }
        });
    if spawned.is_err() {
        REAPER_RUNNING.store(false, Ordering::Release);
    }
}
pub fn close_idle_session() {
    let idle = IDLE_SESSION
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    drop(idle);
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::call::budget::stopwatch::Stopwatch;
    use crate::core::cancel::enter_cancel_scope;
    use crate::core::settings::PasswordSource;
    use crate::core::sql::fake_server::{FakeMysql, spawn_live_mysql};
    use std::sync::Arc;

    const ROW_LIMITS: RowLimits = RowLimits {
        max_rows: 10,
        max_bytes: 1024,
    };
    const TOLERANCE: Duration = Duration::from_millis(300);
    // 기한이나 취소를 무시한 호출(60초)과 구분되는 상한
    const CEILING: Duration = Duration::from_secs(20);
    const WIDE_MS: u64 = 60_000;
    // 전역 유휴 슬롯 공유 테스트 직렬화
    static SESSION_TESTS: Mutex<()> = Mutex::new(());

    fn build_config(server: &FakeMysql) -> MysqlSettings {
        MysqlSettings {
            host: "127.0.0.1".to_string(),
            port: server.port,
            user: "tester".to_string(),
            database: None,
            password: PasswordSource::Unset,
            connect_timeout_ms: WIDE_MS,
            query_timeout_ms: WIDE_MS,
            max_rows: 10,
        }
    }
    fn wait_for_statement(server: &FakeMysql, wanted: &str) -> bool {
        let deadline = Instant::now() + CEILING;
        while Instant::now() < deadline {
            if server.statements().iter().any(|sql| sql == wanted) {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        false
    }
    #[test]
    fn cancel_kills_the_query_and_frees_the_next_call() {
        let _serial = SESSION_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        close_idle_session();
        let server = spawn_live_mysql();
        let config = build_config(&server);
        let flag = Arc::new(AtomicBool::new(false));
        let worker_flag = Arc::clone(&flag);
        let worker_config = config.clone();
        let worker = thread::spawn(move || {
            let _scope = enter_cancel_scope(Some(worker_flag));
            let ran = run_read_only(&worker_config, "SELECT 'HANG'", &ROW_LIMITS, WIDE_MS);
            (ran.map(drop), Instant::now())
        });
        assert!(wait_for_statement(&server, "SELECT 'HANG'"));

        // 1. 취소 직후 다음 호출
        let watch = Stopwatch::start();
        let cancelled_at = Instant::now();
        flag.store(true, Ordering::Relaxed);
        run_read_only(&config, "SELECT 2", &ROW_LIMITS, WIDE_MS).unwrap();
        let next_took = cancelled_at.elapsed();

        // 2. 취소 호출 종료와 서버 문장 중단 (가짜 연결 번호 1)
        let (cancelled, ended_at) = worker.join().unwrap();
        let lap = watch.stop();
        let error = cancelled.unwrap_err();
        assert!(error.contains("cancelled"), "{error}");
        lap.check(next_took, TOLERANCE, CEILING);
        lap.check(ended_at - cancelled_at, TOLERANCE, CEILING);
        assert!(wait_for_statement(&server, "KILL QUERY 1"));
        close_idle_session();
    }
    #[test]
    fn hung_and_trickling_statements_end_at_the_deadline() {
        let _serial = SESSION_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        for sql in ["SELECT 'HANG'", "SELECT 'TRICKLE'"] {
            // 1. 기한 종료 (느린 장비에서 문장 전송 전에 지난 기한은 더 길게 재구성)
            let mut ended = None;
            for timeout_ms in [600, 3_000, 15_000] {
                close_idle_session();
                let server = spawn_live_mysql();
                let config = build_config(&server);
                let limit = Duration::from_millis(timeout_ms);
                let watch = Stopwatch::start();
                let outcome = run_read_only(&config, sql, &ROW_LIMITS, timeout_ms).map(drop);
                let lap = watch.stop();
                let error = outcome.unwrap_err();
                assert!(lap.took >= limit, "{sql}: {lap:?}");
                lap.check(lap.took, limit + TOLERANCE, CEILING);
                if !error.contains("before the statement was sent") {
                    ended = Some((server, config, timeout_ms, error));
                    break;
                }
            }
            let (server, config, timeout_ms, error) = ended.expect("no statement was sent");
            let expected = format!("The statement ran past {timeout_ms} ms and ");
            assert!(error.starts_with(&expected), "{error}");

            // 2. 서버 문장 중단과 다음 호출
            assert!(wait_for_statement(&server, "KILL QUERY 1"));
            let watch = Stopwatch::start();
            run_read_only(&config, "SELECT 2", &ROW_LIMITS, WIDE_MS).unwrap();
            let lap = watch.stop();
            lap.check(lap.took, TOLERANCE, CEILING);
        }
        close_idle_session();
    }
    #[test]
    fn kill_is_confirmed_in_the_wait_or_goes_on_after_it() {
        let server = spawn_live_mysql();
        let mut config = build_config(&server);

        // 1. 시간 초과 호출의 확인 대기 안에 끝나는 중단
        let watch = Stopwatch::start();
        assert!(kill_running_query(&config, 7, CEILING));
        let lap = watch.stop();
        lap.check(lap.took, TIMEOUT_KILL_WAIT, CEILING);
        assert_eq!(server.statements(), ["KILL QUERY 7"]);

        // 2. 확인 전에 끝난 호출의 중단 요청 도달
        kill_running_query(&config, 8, Duration::ZERO);
        assert!(wait_for_statement(&server, "KILL QUERY 8"));

        // 3. 인사말 없는 서버
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        config.port = listener.local_addr().unwrap().port();
        let wait = Duration::from_millis(100);
        let watch = Stopwatch::start();
        assert!(!kill_running_query(&config, 9, wait));
        let lap = watch.stop();
        assert!(lap.took >= wait, "{lap:?}");
        lap.check(lap.took, wait + TOLERANCE, KILL_LIMIT);
    }
    #[test]
    fn silent_handshake_ends_at_the_deadline() {
        let _serial = SESSION_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        close_idle_session();
        // 인사말 없는 서버
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = build_config(&spawn_live_mysql());
        config.port = listener.local_addr().unwrap().port();
        let limit = Duration::from_millis(400);
        let watch = Stopwatch::start();
        let outcome = run_read_only(&config, "SELECT 1", &ROW_LIMITS, 400).map(drop);
        let lap = watch.stop();
        assert!(lap.took >= limit, "{lap:?}");
        lap.check(lap.took, limit + TOLERANCE, CEILING);
        let error = outcome.unwrap_err();
        assert!(error.contains("before the statement was sent"), "{error}");
    }
    #[test]
    fn reuses_the_parked_connection_with_a_new_budget() {
        let _serial = SESSION_TESTS.lock().unwrap_or_else(PoisonError::into_inner);
        close_idle_session();
        let server = spawn_live_mysql();
        let config = build_config(&server);
        run_read_only(&config, "SELECT 1", &ROW_LIMITS, WIDE_MS).unwrap();
        // 첫 호출 기한 경과
        let mut slot = IDLE_SESSION.lock().unwrap_or_else(PoisonError::into_inner);
        let parked = slot.as_mut().expect("no parked connection");
        parked
            .connection
            .set_budget(CallBudget::start(Duration::ZERO));
        drop(slot);
        run_read_only(&config, "SELECT 2", &ROW_LIMITS, WIDE_MS).unwrap();
        close_idle_session();
        assert_eq!(
            server.statements(),
            [
                "SELECT @@SESSION.sql_mode",
                "SET SESSION MAX_EXECUTION_TIME = 59900",
                "START TRANSACTION READ ONLY",
                "SELECT 1",
                "ROLLBACK",
                "START TRANSACTION READ ONLY",
                "SELECT 2",
                "ROLLBACK",
            ]
        );
    }
}

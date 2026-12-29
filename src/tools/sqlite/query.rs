//! query.rs
//! tools::sqlite::query
//!
//! run-sqlite-sql handler: runs any SQL script against a local SQLite file or :memory: on a connection opened per call.
//! Order per call: argument checks, open, guard and watchdog for timeout and cancel, statements in order, commit or rollback, JSON rows.
//!

use super::guard::{GuardState, GuardedConnection};
use super::params::{BindValues, bind_statement, read_bind_values};
use super::render::{render_column_keys, render_row};
use crate::core::cancel::current_cancel_flag;
use crate::core::config::{describe_nearby, resolve_path};
use crate::core::response::{RawResult, max_output_bytes};
use crate::tools::args::common::{bool_field, item_content};
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::{Batch, Connection, ErrorCode, OpenFlags, Statement, ffi};
use serde_json::{Value, json};
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

const DEFAULT_MAX_ROWS: usize = 1_000;
const MAX_ROWS_CAP: usize = 10_000;
const DEFAULT_TIMEOUT_MS: u64 = 30_000;
const TIMEOUT_CAP_MS: u64 = 600_000;
// 오류 위치 앞뒤로 보일 글자 수
const EXCERPT_CHARS: usize = 60;

// 행 수·본문 상한 상태
struct RowCap {
    max_rows: usize,
    max_bytes: usize,
    row_count: usize,
    row_bytes: usize,
    truncated: bool,
}
// 행 반환 문장 1개
struct RowSection {
    statement_no: usize,
    rows: Vec<String>,
}
struct ScriptOutput {
    sections: Vec<RowSection>,
    statement_count: usize,
    column_count: usize,
    row_count: usize,
    truncated: bool,
}
enum ScriptFailure {
    Begin(rusqlite::Error),
    Rejected {
        message: String,
        in_transaction: bool,
    },
    TransactionEnded {
        statement_no: usize,
    },
    Sqlite {
        statement_no: usize,
        error: rusqlite::Error,
        in_transaction: bool,
    },
}

// 1. SQLite query tool --------------------------------------------------------
pub fn handle_run_sqlite_sql(args: &Value) -> RawResult {
    // 1. 경로와 열기 옵션
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if path.is_empty() {
        return RawResult::error("path is required: a SQLite database file path or :memory:");
    }
    if path
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return RawResult::error("URI filenames are not supported: pass a plain file path");
    }
    let read_only = bool_field(args, "readOnly", false);
    let create = bool_field(args, "create", false);
    let transaction = bool_field(args, "transaction", false);
    if create && read_only {
        return RawResult::error("create and readOnly cannot both be true");
    }

    // 2. 상한
    let max_rows = match args.get("maxRows") {
        None | Some(Value::Null) => DEFAULT_MAX_ROWS,
        Some(rows) => match rows.as_u64().filter(|rows| *rows > 0) {
            Some(rows) => usize::try_from(rows)
                .unwrap_or(usize::MAX)
                .min(MAX_ROWS_CAP),
            None => return RawResult::error("maxRows must be a positive integer"),
        },
    };
    let timeout_ms = match args.get("timeout_ms") {
        None | Some(Value::Null) => DEFAULT_TIMEOUT_MS,
        Some(limit) => match limit.as_u64().filter(|limit| *limit > 0) {
            Some(limit) => limit.min(TIMEOUT_CAP_MS),
            None => return RawResult::error("timeout_ms must be a positive integer"),
        },
    };

    // 3. SQL과 바인딩 값
    let sql = match item_content(args, "sql", "sql_path") {
        Ok(sql) => sql,
        Err(error) => return RawResult::error(error),
    };
    if sql.trim().is_empty() {
        return RawResult::error("the SQL is empty");
    }
    let values = match read_bind_values(args) {
        Ok(values) => values,
        Err(error) => return RawResult::error(error),
    };

    // 4. 대상 파일 확인
    let is_memory = path == ":memory:";
    let resolved = if is_memory {
        Ok(PathBuf::from(path))
    } else {
        resolve_path(path)
    };
    let target = match resolved {
        Ok(target) => target,
        Err(error) => return RawResult::error(error),
    };
    let shown = target.display().to_string();
    if !is_memory && target.is_dir() {
        return RawResult::error(format!("Not a database file: {shown} is a directory"));
    }
    let missing = !is_memory && !target.exists();
    if missing && !create {
        return RawResult::error(format!(
            "Database file not found: {shown}{}; pass create:true to create it",
            describe_nearby(&target)
        ));
    }
    if let Some(parent) = target.parent().filter(|parent| missing && !parent.is_dir()) {
        return RawResult::error(format!(
            "Parent directory does not exist: {}",
            parent.display()
        ));
    }

    // 5. 연결
    let access = if read_only {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let creation = if create {
        OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::empty()
    };
    let started = Instant::now();
    let deadline = started + Duration::from_millis(timeout_ms);
    let cancel = current_cancel_flag();
    let opened =
        Connection::open_with_flags(&target, access | creation | OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .and_then(|conn| {
                GuardedConnection::new(conn, GuardState::new(deadline, cancel.clone(), read_only))
            });
    let guard = match opened {
        Ok(guard) => guard,
        Err(error) => return RawResult::error(format!("SQLite open failed for {shown}: {error}")),
    };
    let conn = guard.conn();

    // 6. 시간 제한·취소 감시
    let interrupt = conn.get_interrupt_handle();
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let spawned = thread::Builder::new()
        .name("fs-mcp-sqlite-watch".to_string())
        .spawn(move || {
            while let Err(RecvTimeoutError::Timeout) =
                stop_rx.recv_timeout(Duration::from_millis(50))
            {
                let cancelled = cancel
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed));
                if cancelled || Instant::now() >= deadline {
                    interrupt.interrupt();
                }
            }
        });
    let watchdog = match spawned {
        Ok(watchdog) => watchdog,
        Err(error) => {
            return RawResult::error(format!("SQLite watchdog thread failed to start: {error}"));
        }
    };

    // 7. 실행
    let before_changes = conn.total_changes();
    let begun = if !transaction {
        Ok(())
    } else if read_only {
        conn.execute_batch("BEGIN")
    } else {
        conn.execute_batch("BEGIN IMMEDIATE")
    };
    let outcome = match begun {
        Ok(()) => run_script(
            &guard,
            &sql,
            &values,
            max_rows,
            max_output_bytes() / 2,
            transaction,
        ),
        Err(error) => Err(ScriptFailure::Begin(error)),
    };

    // 8. 확정 (감시 종료 전)
    let committed = match &outcome {
        Ok(output) if transaction && output.statement_count > 0 => {
            if guard.state().is_cancelled() {
                Err(rusqlite::Error::SqliteFailure(
                    ffi::Error::new(ffi::SQLITE_INTERRUPT),
                    None,
                ))
            } else {
                conn.execute_batch("COMMIT")
            }
        }
        _ => Ok(()),
    };
    drop(stop_tx);
    if watchdog.join().is_err() {
        let _ = writeln!(
            io::stderr().lock(),
            "rust-fs-mcp: run-sqlite-sql watchdog thread panicked"
        );
    }

    // 9. 실패 시 롤백 (연결 종료도 롤백)
    let rollback_open = || {
        if conn.is_autocommit() {
            return;
        }
        if let Err(error) = conn.execute_batch("ROLLBACK") {
            let _ = writeln!(
                io::stderr().lock(),
                "rust-fs-mcp: run-sqlite-sql ROLLBACK failed: {error}"
            );
        }
    };
    let describe_failure = |error: &rusqlite::Error, joiner: &str, step: &str, scope: &str| {
        let code = error.sqlite_error_code();
        let busy = matches!(
            code,
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        );
        let interrupted = code == Some(ErrorCode::OperationInterrupted);
        if (busy || interrupted) && guard.state().is_cancelled() {
            return format!("The call was cancelled; {step} was interrupted{scope}");
        }
        if interrupted {
            return format!("The call ran past {timeout_ms} ms; {step} was interrupted{scope}");
        }
        let hint = match (busy, read_only) {
            (true, false) => {
                " — another connection holds the lock; retry, raise timeout_ms, or use readOnly:true"
            }
            (true, true) => " — another connection holds the lock; retry or raise timeout_ms",
            (false, _) => "",
        };
        // 오류 위치 앞뒤만 표시 (rusqlite 문구는 남은 스크립트 전체를 붙임)
        let located = match error {
            rusqlite::Error::SqlInputError {
                msg,
                sql: rest,
                offset,
                ..
            } => usize::try_from(*offset)
                .ok()
                .map(|offset| sql.len().saturating_sub(rest.len()) + offset)
                .and_then(|at| sql.split_at_checked(at))
                .map(|(before, after)| {
                    let line_no = before.matches('\n').count() + 1;
                    let head: Vec<char> = before.chars().rev().take_while(|ch| *ch != '\n').collect();
                    let tail = after.lines().next().unwrap_or_default();
                    let lead: String = head.iter().take(EXCERPT_CHARS).rev().collect();
                    let follow: String = tail.chars().take(EXCERPT_CHARS).collect();
                    let cut_head = if head.len() > EXCERPT_CHARS { "..." } else { "" };
                    let cut_tail = if follow.len() < tail.len() { "..." } else { "" };
                    let column_no = head.len() + 1;
                    format!(
                        "{msg} at line {line_no}, column {column_no}: {cut_head}{lead}{follow}{cut_tail}"
                    )
                }),
            _ => None,
        };
        let detail = located.unwrap_or_else(|| error.to_string());
        format!("SQLite error {joiner} {step}: {detail}{scope}{hint}")
    };
    let committed_scope = |in_transaction: bool| {
        if transaction {
            " (rolled back: nothing from this call was committed)"
        } else if in_transaction {
            " (the open transaction was rolled back; statements before it stay committed)"
        } else {
            " (statements before it stay committed)"
        }
    };
    let output = match outcome {
        Ok(output) => output,
        Err(ScriptFailure::Begin(error)) => {
            return RawResult::error(describe_failure(&error, "at", "BEGIN", ""));
        }
        Err(ScriptFailure::Rejected {
            message,
            in_transaction,
        }) => {
            rollback_open();
            return RawResult::error(format!("{message}{}", committed_scope(in_transaction)));
        }
        Err(ScriptFailure::TransactionEnded { statement_no }) => {
            return RawResult::error(format!(
                "SQLite statement {statement_no} ended the transaction that transaction:true opened (COMMIT, END, or ROLLBACK in the script); later statements were not run, and what that statement committed or rolled back stands"
            ));
        }
        Err(ScriptFailure::Sqlite {
            statement_no,
            error,
            in_transaction,
        }) => {
            rollback_open();
            return RawResult::error(describe_failure(
                &error,
                "in",
                &format!("statement {statement_no}"),
                committed_scope(in_transaction),
            ));
        }
    };

    // 10. 남은 트랜잭션
    if output.statement_count == 0 {
        rollback_open();
        return RawResult::error("the SQL is empty");
    }
    if let Err(error) = committed {
        rollback_open();
        return RawResult::error(describe_failure(
            &error,
            "at",
            "COMMIT",
            committed_scope(true),
        ));
    }
    if !conn.is_autocommit() {
        rollback_open();
        return RawResult::error(
            "The SQL left a transaction open (BEGIN without COMMIT or ROLLBACK), so it was rolled back; finish the transaction in the same call",
        );
    }

    // 11. 결과 본문
    let changes = conn.total_changes() - before_changes;
    let query_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let multi = output.statement_count > 1;
    let sections: Vec<String> = output
        .sections
        .iter()
        .map(|section| {
            let array = if section.rows.is_empty() {
                "[]".to_string()
            } else {
                format!("[\n{}\n]", section.rows.join(",\n"))
            };
            if multi {
                format!("-- statement {}\n{array}", section.statement_no)
            } else {
                array
            }
        })
        .collect();
    let summary = if multi {
        Some(format!(
            "OK ({} statement(s), {changes} row(s) affected)",
            output.statement_count
        ))
    } else if sections.is_empty() {
        Some(format!("OK ({changes} row(s) affected)"))
    } else {
        None
    };
    let lines: Vec<String> = sections.into_iter().chain(summary).collect();
    let mut body = lines.join("\n");
    if output.truncated {
        body.push_str(
            "\n[truncated: more rows exist past the row or size cap; add LIMIT/OFFSET or a narrower WHERE]",
        );
    }
    RawResult::structured(
        body,
        json!({
            "statementCount": output.statement_count,
            "rowCount": output.row_count,
            "columnCount": output.column_count,
            "changes": changes,
            "lastInsertRowid": conn.last_insert_rowid(),
            "truncated": output.truncated,
            "readOnly": read_only,
            "queryMs": query_ms
        }),
    )
}
// 2. Statement run (내부) -----------------------------------------------------
// 스크립트 순차 실행, 첫 오류에서 중단
fn run_script(
    guard: &GuardedConnection,
    sql: &str,
    values: &BindValues,
    max_rows: usize,
    max_bytes: usize,
    transaction: bool,
) -> Result<ScriptOutput, ScriptFailure> {
    // 1. 한 문장 행 수집 (첫 행 항상 유지)
    let collect_rows = |statement: &mut Statement<'_>,
                        keys: &[String],
                        cap: &mut RowCap|
     -> rusqlite::Result<Vec<String>> {
        // 쓰는 문장은 끝까지 실행 (중간에 멈추면 커밋 실패를 놓침)
        let is_writer = !statement.readonly();
        let mut rows = statement.raw_query();
        let mut kept = Vec::new();
        while let Some(row) = rows.next()? {
            // 열 없는 행 = PRAGMA incremental_vacuum 진행 단계
            if keys.is_empty() || (is_writer && cap.truncated) {
                continue;
            }
            let line = render_row(keys, row)?;
            let fits = cap.row_count < cap.max_rows && cap.row_bytes + line.len() <= cap.max_bytes;
            if cap.row_count > 0 && (cap.truncated || !fits) {
                cap.truncated = true;
                if is_writer {
                    continue;
                }
                break;
            }
            cap.row_count += 1;
            cap.row_bytes += line.len() + 2;
            kept.push(line);
        }
        Ok(kept)
    };

    // 2. 문장 순차 실행
    let conn = guard.conn();
    let mut cap = RowCap {
        max_rows,
        max_bytes,
        row_count: 0,
        row_bytes: 0,
        truncated: false,
    };
    let mut sections = Vec::new();
    let mut statement_count = 0;
    let mut column_count = 0;
    let mut batch = Batch::new(conn, sql);
    loop {
        let statement_no = statement_count + 1;
        let in_transaction = !conn.is_autocommit();
        let failure = |error: rusqlite::Error| match guard.state().take_refusal(statement_no) {
            Some(message) => ScriptFailure::Rejected {
                message,
                in_transaction,
            },
            None => ScriptFailure::Sqlite {
                statement_no,
                error,
                in_transaction,
            },
        };
        let Some(mut statement) = batch.next().map_err(failure)? else {
            break;
        };
        guard.install_busy_handler().map_err(failure)?;
        if guard.state().is_stopped() {
            return Err(failure(rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_INTERRUPT),
                None,
            )));
        }
        statement_count = statement_no;
        bind_statement(&mut statement, values, statement_no).map_err(|message| {
            ScriptFailure::Rejected {
                message,
                in_transaction,
            }
        })?;
        let columns: Vec<String> = statement.column_names().map(str::to_string).collect();
        let keys = render_column_keys(&columns);
        guard.state().stepping.set(true);
        let collected = collect_rows(&mut statement, &keys, &mut cap);
        guard.state().stepping.set(false);
        let rows = collected.map_err(failure)?;
        if transaction && conn.is_autocommit() {
            return Err(ScriptFailure::TransactionEnded { statement_no });
        }
        if !keys.is_empty() {
            column_count = keys.len();
            sections.push(RowSection { statement_no, rows });
        }
    }
    Ok(ScriptOutput {
        sections,
        statement_count,
        column_count,
        row_count: cap.row_count,
        truncated: cap.truncated,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::plant_missing_paths;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(name: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "rust-fs-mcp-sqlite-{name}-{}-{stamp}.db",
            std::process::id()
        ))
    }
    fn run_sql(args: Value) -> (RawResult, String) {
        let result = handle_run_sqlite_sql(&args);
        let text = result.content[0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        (result, text)
    }
    fn count_rows(path: &PathBuf) -> i64 {
        let conn = Connection::open(path).unwrap();
        conn.query_row("SELECT count(*) FROM t", [], |row| row.get(0))
            .unwrap()
    }
    #[test]
    fn creates_file_and_runs_multi_statement_script() {
        let path = temp_db("create");
        let (result, text) = run_sql(json!({
            "path": path.display().to_string(),
            "create": true,
            "sql": "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t(name) VALUES ('a'), ('b'); SELECT id, name FROM t ORDER BY id"
        }));
        assert!(!result.is_error, "{text}");
        assert_eq!(
            text,
            "-- statement 3\n[\n{\"id\":1,\"name\":\"a\"},\n{\"id\":2,\"name\":\"b\"}\n]\nOK (3 statement(s), 2 row(s) affected)"
        );
        let structured = result.structured.unwrap();
        assert_eq!(structured["statementCount"], 3);
        assert_eq!(structured["rowCount"], 2);
        assert_eq!(structured["columnCount"], 2);
        assert_eq!(structured["changes"], 2);
        assert_eq!(structured["lastInsertRowid"], 2);
        let (_, single) = run_sql(json!({
            "path": path.display().to_string(),
            "sql": "DELETE FROM t WHERE id = ?",
            "params": [1]
        }));
        assert_eq!(single, "OK (1 row(s) affected)");
        assert_eq!(count_rows(&path), 1);
        std::fs::remove_file(&path).unwrap();
    }
    #[test]
    fn rejects_bad_paths_and_options() {
        let path = temp_db("missing");
        let shown = path.display().to_string();
        let cases = [
            (
                json!({ "sql": "SELECT 1" }),
                "path is required: a SQLite database file path or :memory:".to_string(),
            ),
            (
                json!({ "path": "file:x.db", "sql": "SELECT 1" }),
                "URI filenames are not supported: pass a plain file path".to_string(),
            ),
            (
                json!({ "path": shown, "create": true, "readOnly": true, "sql": "SELECT 1" }),
                "create and readOnly cannot both be true".to_string(),
            ),
            (
                json!({ "path": std::env::temp_dir().display().to_string(), "sql": "SELECT 1" }),
                format!(
                    "Not a database file: {} is a directory",
                    resolve_path(std::env::temp_dir()).unwrap().display()
                ),
            ),
            (
                json!({ "path": ":memory:", "sql": "  " }),
                "the SQL is empty".to_string(),
            ),
            (
                json!({ "path": ":memory:", "sql": "SELECT 1", "maxRows": 0 }),
                "maxRows must be a positive integer".to_string(),
            ),
            (
                json!({ "path": ":memory:", "sql": "SELECT ?" }),
                "statement 1: parameter 1 has no value in params (statements before it stay committed)"
                    .to_string(),
            ),
            (
                json!({ "path": ":memory:", "sql": "SELECT :id", "namedParams": {} }),
                "statement 1: parameter :id has no value in namedParams (statements before it stay committed)"
                    .to_string(),
            ),
        ];
        for (args, expected) in cases {
            let (result, text) = run_sql(args);
            assert!(result.is_error, "{text}");
            assert_eq!(text, format!("Error: {expected}"));
        }
        let nested = path.join("child.db");
        let (_, text) = run_sql(
            json!({ "path": nested.display().to_string(), "create": true, "sql": "SELECT 1" }),
        );
        assert_eq!(
            text,
            format!("Error: Parent directory does not exist: {shown}")
        );
        assert!(!path.exists());
    }
    #[test]
    fn missing_database_names_the_likely_place() {
        let root = resolve_path(temp_db("nearby")).unwrap();
        let cases = plant_missing_paths(&root);
        for (missing, hint) in &cases {
            let shown = missing.display().to_string();
            let (result, text) = run_sql(json!({ "path": shown, "sql": "SELECT 1" }));
            let start = format!(
                "Error: Database file not found: {shown}; nearest existing folder: {}",
                root.display()
            );
            assert!(result.is_error, "{text}");
            assert!(text.starts_with(&start) && text.contains(hint), "{text}");
            assert!(text.ends_with("; pass create:true to create it"), "{text}");
            assert!(!missing.exists());
        }

        // 거부된 표기와 새 파일은 안내 없음
        let shown = cases[0].0.display().to_string();
        let (refused, text) =
            run_sql(json!({ "path": format!("file:{shown}"), "sql": "SELECT 1" }));
        assert!(refused.is_error);
        assert_eq!(
            text,
            "Error: URI filenames are not supported: pass a plain file path"
        );
        let (created, text) =
            run_sql(json!({ "path": shown, "create": true, "sql": "CREATE TABLE t(a)" }));
        assert!(!created.is_error, "{text}");
        assert!(!text.contains("nearest existing folder"), "{text}");
        assert!(cases[0].0.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn binds_params_on_memory_database() {
        let (_, text) = run_sql(
            json!({ "path": ":memory:", "sql": "SELECT ? + ? AS total", "params": [2, 3] }),
        );
        assert_eq!(text, "[\n{\"total\":5}\n]");
        let (_, text) = run_sql(json!({
            "path": ":memory:",
            "sql": "SELECT :id AS id, @name AS name",
            "namedParams": { ":id": 7, "name": "kim" }
        }));
        assert_eq!(text, "[\n{\"id\":7,\"name\":\"kim\"}\n]");
        let (_, text) = run_sql(json!({ "path": ":memory:", "sql": "SELECT 16.0 / 4 AS ratio" }));
        assert_eq!(text, "[\n{\"ratio\":4.0}\n]");
    }
    #[test]
    fn read_only_connection_rejects_writes() {
        let path = temp_db("readonly");
        let shown = path.display().to_string();
        run_sql(json!({ "path": shown, "create": true, "sql": "CREATE TABLE t(a)" }));
        let (result, text) =
            run_sql(json!({ "path": shown, "readOnly": true, "sql": "INSERT INTO t VALUES (1)" }));
        assert!(result.is_error);
        assert!(
            text.starts_with("Error: SQLite error in statement 1: ")
                && text.contains("readonly database")
                && text.ends_with(" (statements before it stay committed)"),
            "{text}"
        );
        let (result, text) = run_sql(
            json!({ "path": shown, "readOnly": true, "sql": "SELECT count(*) AS n FROM t" }),
        );
        assert_eq!(result.structured.unwrap()["readOnly"], true);
        assert_eq!(text, "[\n{\"n\":0}\n]");
        std::fs::remove_file(&path).unwrap();
    }
    #[test]
    fn rolls_back_failed_transaction_and_open_transaction() {
        let path = temp_db("rollback");
        let shown = path.display().to_string();
        run_sql(json!({ "path": shown, "create": true, "sql": "CREATE TABLE t(a)" }));
        let (_, text) = run_sql(json!({
            "path": shown,
            "transaction": true,
            "sql": "INSERT INTO t VALUES (1); INSERT INTO missing VALUES (2)"
        }));
        assert!(
            text.starts_with("Error: SQLite error in statement 2: no such table: missing"),
            "{text}"
        );
        assert!(
            text.ends_with(" (rolled back: nothing from this call was committed)"),
            "{text}"
        );
        assert_eq!(count_rows(&path), 0);
        let (_, text) = run_sql(json!({ "path": shown, "sql": "BEGIN; INSERT INTO t VALUES (1)" }));
        assert_eq!(
            text,
            "Error: The SQL left a transaction open (BEGIN without COMMIT or ROLLBACK), so it was rolled back; finish the transaction in the same call"
        );
        assert_eq!(count_rows(&path), 0);
        let (_, text) = run_sql(
            json!({ "path": shown, "sql": "INSERT INTO t VALUES (1); BEGIN; INSERT INTO t VALUES (2); INSERT INTO missing VALUES (3)" }),
        );
        assert!(
            text.ends_with(
                " (the open transaction was rolled back; statements before it stay committed)"
            ),
            "{text}"
        );
        assert_eq!(count_rows(&path), 1);
        std::fs::remove_file(&path).unwrap();
    }
    #[test]
    fn interrupts_runaway_query_at_timeout() {
        let started = Instant::now();
        let (_, text) = run_sql(json!({
            "path": ":memory:",
            "timeout_ms": 200,
            "sql": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) SELECT count(*) FROM c"
        }));
        assert_eq!(
            text,
            "Error: The call ran past 200 ms; statement 1 was interrupted (statements before it stay committed)"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    #[test]
    fn rejects_extension_loading_and_truncates_rows() {
        let (result, text) =
            run_sql(json!({ "path": ":memory:", "sql": "SELECT load_extension('missing')" }));
        assert!(result.is_error);
        assert!(text.contains("not authorized"), "{text}");
        let (result, text) = run_sql(json!({
            "path": ":memory:",
            "maxRows": 2,
            "sql": "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c LIMIT 5) SELECT x FROM c"
        }));
        assert_eq!(
            text,
            "[\n{\"x\":1},\n{\"x\":2}\n]\n[truncated: more rows exist past the row or size cap; add LIMIT/OFFSET or a narrower WHERE]"
        );
        let structured = result.structured.unwrap();
        assert_eq!(structured["truncated"], true);
        assert_eq!(structured["rowCount"], 2);
    }
}

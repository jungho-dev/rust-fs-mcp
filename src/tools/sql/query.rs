//! query.rs
//! tools::sql::query
//!
//! query-mysql-readonly handler: one read-only statement per call against the server in the config.toml `[mysql]` section.
//! Order per call: configuration check, read-only gate, limits capped by the configured values, serialized run, JSON rows.
//!

use super::gate::check_read_only;
use super::render::render_result_rows;
use super::session::run_read_only;
use crate::core::client::current_client_host;
use crate::core::response::{RawResult, effective_compress, max_output_bytes};
use crate::core::settings::{CompressMode, settings};
use crate::core::sql::{ResultSet, RowLimits, StatementOutcome};
use crate::tools::args::common::item_content;
use serde_json::{Value, json};

// 안내문, 메타데이터, 봉투 몫
const REPLY_RESERVE_BYTES: usize = 1_024;

// 1. MySQL query tool ---------------------------------------------------------
pub fn handle_query_mysql_readonly(args: &Value) -> RawResult {
    // 1. 설정 확인
    let Some(config) = settings().mysql.as_ref() else {
        return RawResult::error(
            "query-mysql-readonly is not configured: add a [mysql] section with host and user (plus database and password_env or password_dpapi) to the rust-fs-mcp config.toml, then restart the server",
        );
    };

    // 2. 문장과 읽기 전용 게이트
    let sql = match item_content(args, "sql", "sql_path") {
        Ok(sql) => sql,
        Err(error) => return RawResult::error(error),
    };
    if let Err(reason) = check_read_only(&sql) {
        return RawResult::error(format!("Rejected by the read-only gate: {reason}"));
    }

    // 3. 상한 (설정값 이내)
    let max_rows = match args.get("maxRows") {
        None | Some(Value::Null) => config.max_rows,
        Some(rows) => match rows.as_u64().filter(|rows| *rows > 0) {
            Some(rows) => usize::try_from(rows)
                .unwrap_or(usize::MAX)
                .min(config.max_rows),
            None => return RawResult::error("maxRows must be a positive integer"),
        },
    };
    let timeout_ms = match args.get("timeout_ms") {
        None | Some(Value::Null) => config.query_timeout_ms,
        Some(limit) => match limit.as_u64().filter(|limit| *limit > 0) {
            Some(limit) => limit.min(config.query_timeout_ms),
            None => return RawResult::error("timeout_ms must be a positive integer"),
        },
    };
    // 열 이름 반복분 여유
    let limits = RowLimits {
        max_rows,
        max_bytes: max_output_bytes() / 2,
    };

    // 4. 실행과 결과
    let run = match run_read_only(config, sql.trim(), &limits, timeout_ms) {
        Ok(run) => run,
        Err(error) => return RawResult::error(error),
    };
    let query_ms = u64::try_from(run.elapsed.as_millis()).unwrap_or(u64::MAX);
    match run.outcome {
        StatementOutcome::Rows(result) => {
            let mode = effective_compress(current_client_host());
            build_rows_reply(&result, mode, query_ms)
        }
        StatementOutcome::Done(summary) => RawResult::structured(
            format!("OK ({} row(s) affected)", summary.affected_rows),
            json!({
                "affectedRows": summary.affected_rows,
                "warnings": summary.warnings,
                "queryMs": query_ms
            }),
        ),
    }
}

// 2. (내부) Rows reply --------------------------------------------------------
fn build_rows_reply(result: &ResultSet, mode: CompressMode, query_ms: u64) -> RawResult {
    // 온전한 행 본문
    let room = max_output_bytes().saturating_sub(REPLY_RESERVE_BYTES);
    let (mut body, shown) = render_result_rows(result, room, mode);
    let truncated = result.truncated || shown < result.rows.len();
    if truncated {
        body.push_str(
            "\n[truncated: more rows exist past the row or size cap; add LIMIT/OFFSET or a narrower WHERE]",
        );
    }
    RawResult::structured(
        body,
        json!({
            "rowCount": shown,
            "columnCount": result.columns.len(),
            "truncated": truncated,
            "queryMs": query_ms
        }),
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::response::probe_sent_reply;
    use crate::core::sql::{BINARY_CHARSET, ColumnMeta, column_type};

    #[test]
    fn row_cut_inside_itself_is_marked_as_truncated() {
        let column = ColumnMeta {
            name: "a".to_string(),
            column_type: column_type::VAR_STRING,
            flags: 0,
            charset: BINARY_CHARSET,
            decimals: 0,
        };
        let (lossless, off) = (CompressMode::Lossless, CompressMode::Off);
        // (값, 모드, 잘림 여부)
        for (cell, mode, is_cut) in [
            ("x".repeat(60_000), lossless, true),
            ("x".repeat(60_000), off, true),
            ("x".repeat(29_000), lossless, false),
            ("x".repeat(29_000), off, false),
            // 바이트만 한도를 넘는 한글
            ("가".repeat(11_000), lossless, false),
        ] {
            let length = cell.len();
            let result = ResultSet {
                columns: vec![column.clone()],
                rows: vec![vec![Some(cell.into_bytes())]],
                truncated: false,
            };
            let reply = build_rows_reply(&result, mode, 0);
            assert_eq!(reply.structured.as_ref().unwrap()["rowCount"], 1);
            let sent = probe_sent_reply("query-mysql-readonly", reply, mode);
            assert_eq!(sent, [is_cut; 2], "{length} {mode:?}");
        }
    }
}

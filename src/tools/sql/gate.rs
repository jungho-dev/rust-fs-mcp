//! gate.rs
//! tools::sql::gate
//!
//! Read-only gate for query-mysql-readonly: accepts exactly one SELECT, SHOW, DESCRIBE, EXPLAIN, or WITH ... SELECT statement.
//! Rejects multiple statements, executable comments, timeout-lifting hints, writes behind WITH, locking reads,
//! blocking, server-file, sequence, or server administration functions, EXPLAIN ANALYZE, and INTO OUTFILE / DUMPFILE.
//! The scanner splits tokens where the MySQL and MariaDB lexers do and refuses control characters outside quotes.
//! The gate is one layer only: the handler also runs every statement inside a READ ONLY transaction
//! on a connection that never negotiates multi-statement support.
//!

// 허용 선두 키워드
const READ_STATEMENTS: [&str; 6] = ["SELECT", "SHOW", "DESCRIBE", "DESC", "EXPLAIN", "WITH"];
// 대기·잠금·서버 파일·시퀀스 변경 함수
const BLOCKED_FUNCTIONS: [&str; 80] = [
    "SLEEP",
    "BENCHMARK",
    "GET_LOCK",
    "RELEASE_LOCK",
    "RELEASE_ALL_LOCKS",
    "LOAD_FILE",
    "MASTER_POS_WAIT",
    "SOURCE_POS_WAIT",
    "WAIT_FOR_EXECUTED_GTID_SET",
    "WAIT_UNTIL_SQL_THREAD_AFTER_GTIDS",
    "MASTER_GTID_WAIT",
    "WSREP_SYNC_WAIT_UPTO_GTID",
    "NEXTVAL",
    "SETVAL",
    // 서버 상태를 바꾸는 플러그인·컴포넌트 함수 (READ ONLY 트랜잭션 무관)
    "SERVICE_GET_READ_LOCKS",
    "SERVICE_GET_WRITE_LOCKS",
    "SERVICE_RELEASE_LOCKS",
    "VERSION_TOKENS_SET",
    "VERSION_TOKENS_EDIT",
    "VERSION_TOKENS_DELETE",
    "VERSION_TOKENS_LOCK_EXCLUSIVE",
    "VERSION_TOKENS_LOCK_SHARED",
    "VERSION_TOKENS_UNLOCK",
    "GROUP_REPLICATION_SET_AS_PRIMARY",
    "GROUP_REPLICATION_SWITCH_TO_MULTI_PRIMARY_MODE",
    "GROUP_REPLICATION_SWITCH_TO_SINGLE_PRIMARY_MODE",
    "GROUP_REPLICATION_SET_COMMUNICATION_PROTOCOL",
    "GROUP_REPLICATION_SET_WRITE_CONCURRENCY",
    "GROUP_REPLICATION_ENABLE_MEMBER_ACTION",
    "GROUP_REPLICATION_DISABLE_MEMBER_ACTION",
    "GROUP_REPLICATION_RESET_MEMBER_ACTIONS",
    "ASYNCHRONOUS_CONNECTION_FAILOVER_ADD_MANAGED",
    "ASYNCHRONOUS_CONNECTION_FAILOVER_ADD_SOURCE",
    "ASYNCHRONOUS_CONNECTION_FAILOVER_DELETE_MANAGED",
    "ASYNCHRONOUS_CONNECTION_FAILOVER_DELETE_SOURCE",
    "ASYNCHRONOUS_CONNECTION_FAILOVER_RESET",
    "AUDIT_API_MESSAGE_EMIT_UDF",
    "AUDIT_LOG_ENCRYPTION_PASSWORD_SET",
    "AUDIT_LOG_FILTER_FLUSH",
    "AUDIT_LOG_FILTER_REMOVE_FILTER",
    "AUDIT_LOG_FILTER_REMOVE_USER",
    "AUDIT_LOG_FILTER_SET_FILTER",
    "AUDIT_LOG_FILTER_SET_USER",
    "AUDIT_LOG_ROTATE",
    "FIREWALL_GROUP_DELIST",
    "FIREWALL_GROUP_ENLIST",
    "FIREWALL_GROUP_REMOVE",
    "FIREWALL_GROUP_RENAME",
    "SET_FIREWALL_GROUP_MODE",
    "SET_FIREWALL_MODE",
    "MYSQL_FIREWALL_FLUSH_STATUS",
    "READ_FIREWALL_GROUP_ALLOWLIST",
    "READ_FIREWALL_GROUPS",
    "READ_FIREWALL_USERS",
    "READ_FIREWALL_WHITELIST",
    "FLUSH_REWRITE_RULES",
    "LOAD_REWRITE_RULES",
    "GEN_DICTIONARY_DROP",
    "GEN_DICTIONARY_LOAD",
    "MASKING_DICTIONARIES_FLUSH",
    "MASKING_DICTIONARY_REMOVE",
    "MASKING_DICTIONARY_TERM_ADD",
    "MASKING_DICTIONARY_TERM_REMOVE",
    "KEYRING_AWS_ROTATE_CMK",
    "KEYRING_AWS_ROTATE_KEYS",
    "KEYRING_HASHICORP_UPDATE_CONFIG",
    "KEYRING_KEY_GENERATE",
    "KEYRING_KEY_REMOVE",
    "KEYRING_KEY_STORE",
    "MYSQL_REST_SERVICE_RESTART",
    "MYSQL_REST_SERVICE_START",
    "MYSQL_REST_SERVICE_STOP",
    "OPTION_TRACKER_OPTION_REGISTER",
    "OPTION_TRACKER_OPTION_UNREGISTER",
    "OPTION_TRACKER_USAGE_SET",
    "SPIDER_BG_DIRECT_SQL",
    "SPIDER_COPY_TABLES",
    "SPIDER_DIRECT_SQL",
    "SPIDER_FLUSH_TABLE_MON_CACHE",
    "MROONGA_COMMAND",
];
const WRITE_KEYWORDS: [&str; 4] = ["INSERT", "UPDATE", "DELETE", "REPLACE"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SqlToken<'a> {
    Word(&'a str),
    // 문자열·백틱 식별자 (따옴표 안쪽)
    Quoted(&'a str),
    Symbol(u8),
}
// 1. Read-only gate -----------------------------------------------------------
pub(super) fn check_read_only(sql: &str) -> Result<(), String> {
    // 1. 단일 문장
    let tokens = scan_sql_tokens(sql)?;
    let body = match tokens
        .iter()
        .position(|token| *token == SqlToken::Symbol(b';'))
    {
        Some(end) if end + 1 < tokens.len() => {
            return Err("only one statement per call is allowed".to_string());
        }
        Some(end) => &tokens[..end],
        None => &tokens[..],
    };

    // 2. 선두 키워드
    let lead = body
        .iter()
        .find(|token| **token != SqlToken::Symbol(b'('))
        .and_then(|token| match token {
            SqlToken::Word(word) => Some(word.to_ascii_uppercase()),
            _ => None,
        });
    let Some(lead) = lead else {
        return Err("the statement is empty".to_string());
    };
    if !READ_STATEMENTS.contains(&lead.as_str()) {
        return Err(format!(
            "only SELECT, SHOW, DESCRIBE, EXPLAIN, and WITH ... SELECT are allowed (statement starts with {lead})"
        ));
    }

    // 3. 금지 구문
    let word_at = |index: usize| match body.get(index) {
        Some(SqlToken::Word(word)) => word.to_ascii_uppercase(),
        _ => String::new(),
    };
    let mut depth = 0usize;
    for (index, token) in body.iter().enumerate() {
        let word = match token {
            SqlToken::Symbol(b'(') => {
                depth += 1;
                continue;
            }
            SqlToken::Symbol(b')') => {
                depth = depth.saturating_sub(1);
                continue;
            }
            SqlToken::Word(word) => word.to_ascii_uppercase(),
            // 따옴표 식별자 함수 호출
            SqlToken::Quoted(name) => {
                let name = name.to_ascii_uppercase();
                if body.get(index + 1) == Some(&SqlToken::Symbol(b'('))
                    && BLOCKED_FUNCTIONS.contains(&name.as_str())
                {
                    return Err(format!("{name}() is not allowed"));
                }
                continue;
            }
            _ => continue,
        };
        let next = word_at(index + 1);
        let is_call = body.get(index + 1) == Some(&SqlToken::Symbol(b'('));
        match word.as_str() {
            "INTO" if next == "OUTFILE" || next == "DUMPFILE" => {
                return Err(format!("INTO {next} writes a file on the server"));
            }
            "FOR" if next == "UPDATE" || next == "SHARE" => {
                return Err(format!("FOR {next} is a locking read"));
            }
            "NEXT" if next == "VALUE" && word_at(index + 2) == "FOR" => {
                return Err("NEXT VALUE FOR advances a sequence".to_string());
            }
            "LOCK" if next == "IN" && word_at(index + 2) == "SHARE" => {
                return Err("LOCK IN SHARE MODE is a locking read".to_string());
            }
            "ANALYZE" if matches!(lead.as_str(), "EXPLAIN" | "DESCRIBE" | "DESC") => {
                return Err("EXPLAIN ANALYZE executes the statement; use plain EXPLAIN".to_string());
            }
            // REPLACE(), INSERT() 함수 호출과 열 이름 t.update 는 쓰기 아님
            _ if lead == "WITH"
                && depth == 0
                && !is_call
                && (index == 0 || body[index - 1] != SqlToken::Symbol(b'.'))
                && WRITE_KEYWORDS.contains(&word.as_str()) =>
            {
                return Err(format!("WITH may only lead a SELECT (found {word})"));
            }
            _ if is_call && BLOCKED_FUNCTIONS.contains(&word.as_str()) => {
                return Err(format!("{word}() is not allowed"));
            }
            _ => {}
        }
    }
    Ok(())
}
// 2. Token scanner ------------------------------------------------------------
fn scan_sql_tokens(sql: &str) -> Result<Vec<SqlToken<'_>>, String> {
    // 1. 숫자열 끝
    let bytes = sql.as_bytes();
    let find_digits_end = |start: usize| {
        bytes[start..]
            .iter()
            .position(|byte| !byte.is_ascii_digit())
            .map_or(bytes.len(), |length| start + length)
    };

    // 2. 실수 끝 (정수와 숫자로 시작하는 이름은 None)
    let find_real_end = |start: usize| {
        let whole_end = find_digits_end(start);
        let mut end = whole_end;
        if bytes.get(end) == Some(&b'.') {
            let fraction_end = find_digits_end(end + 1);
            // 숫자 없는 점은 구분자
            if fraction_end == start + 1 {
                return None;
            }
            end = fraction_end;
        }
        if end > start && matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent_start = end + 1 + sign;
            let exponent_end = find_digits_end(exponent_start);
            if exponent_end > exponent_start {
                end = exponent_end;
            }
        }
        (end > whole_end).then_some(end)
    };

    // 3. 제어 문자 (공백 0x09~0x0D 제외)
    let check_control = |text: &[u8]| {
        text.iter()
            .find(|byte| byte.is_ascii_control() && !matches!(byte, 0x09..=0x0D))
            .map_or(Ok(()), |byte| {
                Err(format!(
                    "control character 0x{byte:02X} is not allowed outside quotes"
                ))
            })
    };

    // 4. 토큰 분리
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        // 실수 뒤 글자는 새 토큰 (1.0FOR, 1e5INTO)
        if let Some(end) = find_real_end(index) {
            tokens.push(SqlToken::Word(&sql[index..end]));
            index = end;
            continue;
        }
        let byte = bytes[index];
        match byte {
            b' ' | 0x09..=0x0D => index += 1,
            // 줄 주석 (-- 뒤 공백 필수)
            _ if byte == b'#'
                || (bytes[index..].starts_with(b"--")
                    && bytes
                        .get(index + 2)
                        .is_none_or(|next| *next == b' ' || next.is_ascii_control())) =>
            {
                let end =
                    memchr::memchr(b'\n', &bytes[index..]).map_or(bytes.len(), |end| index + end);
                check_control(&bytes[index..end])?;
                index = end;
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let Some(length) = memchr::memmem::find(&bytes[index + 2..], b"*/") else {
                    return Err("unterminated /* comment".to_string());
                };
                let comment = &sql[index + 2..index + 2 + length];
                check_control(comment.as_bytes())?;
                // 실행 주석 (MySQL /*!, MariaDB /*M!)
                if comment.starts_with('!') || comment.starts_with("M!") {
                    return Err("executable comments (/*! ... */) are not allowed".to_string());
                }
                let hint = comment.to_ascii_uppercase();
                if comment.starts_with('+')
                    && (hint.contains("SET_VAR") || hint.contains("MAX_EXECUTION_TIME"))
                {
                    return Err(
                        "optimizer hints that change session variables or the time limit are not allowed"
                            .to_string(),
                    );
                }
                index += length + 4;
            }
            b'\'' | b'"' | b'`' => {
                // 닫는 따옴표 탐색 (중복 따옴표, 백슬래시 이스케이프)
                let mut cursor = index + 1;
                loop {
                    match bytes.get(cursor) {
                        None => return Err("unterminated quoted text".to_string()),
                        Some(b'\\') if byte != b'`' => cursor += 2,
                        Some(found) if *found == byte && bytes.get(cursor + 1) == Some(&byte) => {
                            cursor += 2;
                        }
                        Some(found) if *found == byte => break,
                        Some(_) => cursor += 1,
                    }
                }
                tokens.push(SqlToken::Quoted(&sql[index + 1..cursor]));
                index = cursor + 1;
            }
            // MariaDB NULL 약어 (\N 뒤 글자는 새 토큰)
            b'\\' if bytes.get(index + 1) == Some(&b'N') => {
                tokens.push(SqlToken::Symbol(byte));
                index += 2;
            }
            _ if byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80 => {
                let start = index;
                while bytes.get(index).is_some_and(|next| {
                    next.is_ascii_alphanumeric() || *next == b'_' || *next == b'$' || *next >= 0x80
                }) {
                    index += 1;
                }
                tokens.push(SqlToken::Word(&sql[start..index]));
            }
            _ => {
                check_control(&bytes[index..=index])?;
                tokens.push(SqlToken::Symbol(byte));
                index += 1;
            }
        }
    }
    Ok(tokens)
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_read_statements() {
        let accepted = [
            "SELECT 1",
            "select id, name from sample_table where id = 1 limit 10;",
            "  -- leading comment\n  SELECT 1 ;  -- trailing\n",
            "# hash comment\nSHOW TABLES",
            "SHOW CREATE TABLE `sample_table`",
            "SHOW INDEX FROM sample_table",
            "DESCRIBE sample_table",
            "desc sample_table",
            "EXPLAIN SELECT * FROM sample_table WHERE id = 1",
            "EXPLAIN FORMAT=JSON SELECT 1",
            "EXPLAIN UPDATE sample_table SET name = 'x' WHERE id = 1",
            "WITH recent AS (SELECT id FROM sample_table) SELECT * FROM recent",
            "(SELECT 1) UNION ALL (SELECT 2)",
            "SELECT 'FOR UPDATE; DROP TABLE x' AS text_value",
            "SELECT \"it's\" AS quoted, 'a''b' AS doubled, 'c\\'d' AS escaped",
            "SELECT `update`, `delete` FROM sample_table",
            "SELECT /* plain comment */ 1",
            "SELECT /*+ INDEX(sample_table idx_name) */ id FROM sample_table",
            "SELECT sleep_count, benchmark_score FROM sample_table",
            "SELECT 5--3",
            "SELECT id INTO @picked FROM sample_table LIMIT 1",
            "WITH t AS (SELECT 1 x) SELECT REPLACE(x, '1', '2'), INSERT('abc', 1, 1, 'z') FROM t",
            "WITH `cte` (a) AS (SELECT 1) SELECT a FROM `cte`",
            "SELECT `sleep` FROM sample_table",
            "SELECT 한글열 FROM 표",
            "SELECT '한글 \u{b}\u{1}\u{0} 값' AS 이름 -- 설명\n",
            "SELECT\u{b}1,\u{c}2\r\nFROM\tsample_table",
            "SELECT 1.5, .5, 1., 1e5, 1.5E-3, 0x1F, 0b01, 1abc FROM t1.2024_sales",
            "SELECT id FROM sample_table WHERE rate > 1.0 AND ratio < 1e-3 LIMIT 5",
            "WITH RECURSIVE seq AS (SELECT 1 n UNION ALL SELECT n + 1 FROM seq WHERE n < 5) SELECT n FROM seq",
            "EXPLAIN FORMAT=TREE SELECT * FROM sample_table",
            "SELECT /* 한글 주석 */ next, value FROM sample_table",
            "SELECT setval, nextval FROM sample_table",
            "SELECT \\N AS empty",
            "SELECT IS_FREE_LOCK('name'), IS_USED_LOCK('name')",
            "SELECT version_tokens_show(), group_replication_get_write_concurrency()",
            "SELECT keyring_key_store FROM sample_table",
            "SELECT s.id FROM sample_table s WHERE s.lock IN (1, 3)",
            "WITH t AS (SELECT * FROM sample_table) SELECT t.update, t.`delete` FROM t",
        ];
        for sql in accepted {
            assert_eq!(check_read_only(sql), Ok(()), "{sql}");
        }
    }
    #[test]
    fn rejects_writes_and_side_effects() {
        let rejected = [
            ("", "empty"),
            ("   -- only a comment\n", "empty"),
            (";", "empty"),
            ("INSERT INTO sample_table VALUES (1)", "INSERT"),
            ("update sample_table set name = 'x'", "UPDATE"),
            ("DELETE FROM sample_table", "DELETE"),
            ("DROP TABLE sample_table", "DROP"),
            ("SET SESSION TRANSACTION READ WRITE", "SET"),
            ("USE other_schema", "USE"),
            ("CALL sample_procedure()", "CALL"),
            ("LOCK TABLES sample_table WRITE", "LOCK"),
            ("SELECT 1; DELETE FROM sample_table", "one statement"),
            ("SELECT 1;;", "one statement"),
            ("SELECT * FROM sample_table FOR UPDATE", "locking read"),
            ("SELECT * FROM sample_table for share", "locking read"),
            (
                "SELECT * FROM sample_table LOCK IN SHARE MODE",
                "locking read",
            ),
            (
                "SELECT s.lock IN (1) FROM sample_table s LOCK /* c */ IN\nshare MODE",
                "locking read",
            ),
            (
                "WITH old AS (SELECT 1 id) DELETE t.* FROM sample_table t",
                "WITH",
            ),
            ("SELECT SLEEP(5)", "SLEEP()"),
            ("select benchmark (1000000, md5('x'))", "BENCHMARK()"),
            ("SELECT GET_LOCK('name', 10)", "GET_LOCK()"),
            ("SELECT `GET_LOCK`('name', 0)", "GET_LOCK()"),
            ("SELECT `sleep` (5)", "SLEEP()"),
            ("SHOW TABLES WHERE `BENCHMARK`(1e9, 1)", "BENCHMARK()"),
            ("SELECT \"LOAD_FILE\"('/etc/hosts')", "LOAD_FILE()"),
            ("SELECT LOAD_FILE('/etc/passwd')", "LOAD_FILE()"),
            (
                "SELECT * FROM sample_table INTO OUTFILE '/tmp/x'",
                "OUTFILE",
            ),
            ("SELECT 1 INTO DUMPFILE '/tmp/x'", "DUMPFILE"),
            (
                "EXPLAIN ANALYZE SELECT * FROM sample_table",
                "EXPLAIN ANALYZE",
            ),
            ("/*!50000 DROP TABLE sample_table */ SELECT 1", "executable"),
            ("SELECT /*M!100100 1, */ 2", "executable"),
            ("SELECT /*+ MAX_EXECUTION_TIME(600000) */ 1", "hints"),
            ("SELECT /*+ set_var(sql_mode='') */ 1", "hints"),
            (
                "WITH old AS (SELECT id FROM sample_table) DELETE FROM sample_table WHERE id IN (SELECT id FROM old)",
                "WITH",
            ),
            ("SELECT 1 INTO\u{b}OUTFILE '/tmp/x'", "OUTFILE"),
            ("SELECT LOAD_FILE\u{b}('/etc/passwd')", "LOAD_FILE()"),
            ("SELECT GET_LOCK\u{b}('a', 9)", "GET_LOCK()"),
            ("SELECT SLEEP\u{b}(5)", "SLEEP()"),
            ("SELECT * FROM sample_table FOR\u{b}UPDATE", "locking read"),
            ("SELECT 1 INTO\u{1}OUTFILE '/tmp/x'", "0x01"),
            ("SELECT\u{7f}1", "0x7F"),
            ("SELECT 1 -- note\u{0} INTO OUTFILE '/tmp/x'", "0x00"),
            ("SELECT 1 # note\u{0}", "0x00"),
            ("SELECT /* \u{1b} */ 1", "0x1B"),
            ("SELECT 1.5INTO OUTFILE '/tmp/x'", "OUTFILE"),
            ("SELECT .5INTO DUMPFILE '/tmp/x'", "DUMPFILE"),
            ("SELECT 1.INTO OUTFILE '/tmp/x'", "OUTFILE"),
            ("SELECT 1e5INTO OUTFILE '/tmp/x'", "OUTFILE"),
            ("SELECT * FROM t WHERE a = 1.0FOR UPDATE", "locking read"),
            ("SELECT * FROM t WHERE a = 1.5E+3FOR SHARE", "locking read"),
            (
                "SELECT * FROM t WHERE a = 1e-1LOCK IN SHARE MODE",
                "locking read",
            ),
            ("SELECT \\NINTO OUTFILE '/tmp/x'", "OUTFILE"),
            ("SELECT MASTER_GTID_WAIT('0-1-1')", "MASTER_GTID_WAIT()"),
            (
                "SELECT WSREP_SYNC_WAIT_UPTO_GTID('0-1-1')",
                "WSREP_SYNC_WAIT_UPTO_GTID()",
            ),
            ("SELECT SETVAL(seq, 1)", "SETVAL()"),
            ("SELECT nextval(seq)", "NEXTVAL()"),
            (
                "SELECT service_get_write_locks('space', 'name', 10)",
                "SERVICE_GET_WRITE_LOCKS()",
            ),
            (
                "SELECT `group_replication_set_as_primary`('id')",
                "GROUP_REPLICATION_SET_AS_PRIMARY()",
            ),
            (
                "SELECT spider_direct_sql('DROP TABLE t', '', 'srv \"s\"')",
                "SPIDER_DIRECT_SQL()",
            ),
            ("SELECT NEXT VALUE FOR seq", "NEXT VALUE FOR"),
            ("SELECT 'unterminated", "unterminated"),
            ("SELECT 1 /* open", "unterminated"),
        ];
        for (sql, reason) in rejected {
            let error = check_read_only(sql).expect_err(sql);
            assert!(error.contains(reason), "{sql}: {error}");
        }
    }
}

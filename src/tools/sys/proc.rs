//! proc.rs
//! tools::sys::proc
//!
//! list-processes handler: reads the process table in-process through wtsapi32, with no child process.
//! WTS names every process, session, and working set without opening them, elevated or not.
//! Its working set is 32-bit, so each returned row is read again at full width where the OS permits.
//! The first text line says how many of the matching processes are listed, and why some are not.
//! A plain name that matches nothing is answered with the running names that contain it.
//!

use crate::core::response::{RawResult, max_output_bytes};
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

// 프로세스 한 행
struct TaskRow {
    name: String,
    pid: u32,
    session: String,
    session_id: u32,
    mem_kb: u64,
}

// 1. Process list -------------------------------------------------------------
pub fn handle_list_processes(args: &Value) -> RawResult {
    // 1. Windows 전용
    if !cfg!(windows) {
        return RawResult::error("list-processes is only available on Windows");
    }

    // 2. 인자 검증
    let pattern = match args.get("name") {
        None | Some(Value::Null) => None,
        // 빈 이름 = 미지정
        Some(Value::String(name)) => Some(name.to_lowercase()).filter(|name| !name.is_empty()),
        Some(_) => return RawResult::error("name must be a string"),
    };
    let pids: Option<HashSet<u64>> = match args.get("pids") {
        None | Some(Value::Null) => None,
        Some(Value::Array(entries)) if entries.iter().all(Value::is_u64) => {
            Some(entries.iter().filter_map(Value::as_u64).collect())
        }
        Some(_) => return RawResult::error("pids must be an array of non-negative integers"),
    };
    let limit = args.get("maxResults").filter(|limit| !limit.is_null());
    let max_results = match limit.map(Value::as_u64) {
        None => 200,
        Some(Some(limit @ 1..=2000)) => limit as usize,
        Some(_) => return RawResult::error("maxResults must be between 1 and 2000"),
    };

    // 3. 프로세스 표
    let rows = match process_table::list_processes() {
        Ok(rows) => rows,
        Err(error) => return RawResult::error(format!("list-processes: {error}")),
    };

    // 4. 이름·PID 필터 (AND)
    let bare_pattern = pattern.as_deref().is_some_and(|text| !text.contains('.'));
    let mut matched: Vec<TaskRow> = Vec::new();
    // 글롭 없는 이름을 일부로 가진 이름들
    let is_plain = pattern
        .as_deref()
        .is_some_and(|text| !text.contains(['*', '?']));
    let mut near: BTreeSet<String> = BTreeSet::new();
    for row in rows {
        if pids
            .as_ref()
            .is_some_and(|pids| !pids.contains(&u64::from(row.pid)))
        {
            continue;
        }
        let lowered = row.name.to_lowercase();
        let stem = lowered.strip_suffix(".exe").filter(|_| bare_pattern);
        if let Some(pattern) = &pattern
            && !matches_glob(pattern, &lowered)
            && !stem.is_some_and(|stem| matches_glob(pattern, stem))
        {
            if is_plain && lowered.contains(pattern.as_str()) {
                near.insert(row.name);
            }
            continue;
        }
        matched.push(row);
    }

    // 5. 응답 구성
    let count = matched.len();
    matched.truncate(max_results);
    // 4 GiB 이상도 맞는 메모리 값
    for row in &mut matched {
        if let Some(bytes) = process_table::read_working_set(row.pid) {
            row.mem_kb = bytes / 1024;
        }
    }
    // 응답 예산 80% (이스케이프 여유)
    let (mut text, shown) = render_table(&matched, count, max_output_bytes() * 4 / 5);
    matched.truncate(shown);
    if let Some(name) = pattern.filter(|_| count == 0 && !near.is_empty()) {
        let names: Vec<&str> = near.iter().take(5).map(String::as_str).collect();
        let more = if near.len() > names.len() {
            ", ..."
        } else {
            ""
        };
        text.push_str(&format!(
            "; name matches the whole image name, and these contain it: {}{more} (send *{name}* for a part)",
            names.join(", ")
        ));
    }
    let processes: Vec<Value> = matched
        .iter()
        .map(|row| {
            json!({
                "pid": row.pid,
                "name": row.name,
                "memKb": row.mem_kb,
                "session": row.session,
                "sessionId": row.session_id,
            })
        })
        .collect();
    RawResult::structured(
        text,
        json!({ "count": count, "truncated": shown < count, "processes": processes }),
    )
}
// 표시 수와 전체 수를 앞세운 표 (room 바이트 안의 행만)
fn render_table(rows: &[TaskRow], count: usize, room: usize) -> (String, usize) {
    let mut table = String::from("PID\tNAME\tMEM_KB\tSESSION");
    if count == 0 {
        table.push_str("\n0 processes");
        return (table, 0);
    }
    let mut shown = 0usize;
    for row in rows {
        // 이름 없는 세션 (연결이 끊긴 원격 세션)
        let session = if row.session.is_empty() {
            format!("id {}", row.session_id)
        } else {
            row.session.clone()
        };
        let line = format!("\n{}\t{}\t{}\t{session}", row.pid, row.name, row.mem_kb);
        if table.len() + line.len() > room {
            break;
        }
        table.push_str(&line);
        shown += 1;
    }
    let reason = if shown < rows.len() {
        "; the output limit was reached, so narrow with name or pids"
    } else if shown < count {
        "; maxResults was reached, so raise it (up to 2000) or narrow with name or pids"
    } else {
        ""
    };
    (
        format!("{shown} of {count} processes{reason}\n{table}"),
        shown,
    )
}
// 소문자 글롭 일치 (* ? 만 특수)
fn matches_glob(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let mut cursor = 0usize;
    let mut position = 0usize;
    let mut star: Option<(usize, usize)> = None;
    while position < name.len() {
        let wanted = pattern.get(cursor).copied();
        if wanted == Some('*') {
            star = Some((cursor, position));
            cursor += 1;
            continue;
        }
        if wanted.is_some_and(|ch| ch == '?' || ch == name[position]) {
            cursor += 1;
            position += 1;
            continue;
        }
        let Some((star_cursor, star_position)) = star else {
            return false;
        };
        cursor = star_cursor + 1;
        position = star_position + 1;
        star = Some((star_cursor, position));
    }
    pattern.iter().skip(cursor).all(|ch| *ch == '*')
}
// 2. Windows process table ----------------------------------------------------
#[cfg(windows)]
mod process_table {
    use super::TaskRow;
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io::Error;
    use std::ptr;
    use std::time::Duration;

    // 시험용으로 앞에 끼우는 OS 오류 번호
    #[cfg(test)]
    thread_local! {
        pub(super) static PLANTED_ERRORS: std::cell::RefCell<Vec<i32>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    type Handle = *mut c_void;
    const WTS_ANY_SESSION: u32 = 0xFFFF_FFFE;
    const WTS_PROCESS_INFO_LEVEL: u32 = 1;
    // 목록을 뜨는 동안 프로세스가 늘어 버퍼가 모자란 때의 오류
    const ERROR_BAD_LENGTH: i32 = 24;
    const LIST_ATTEMPTS: u32 = 20;
    const LIST_RETRY_PAUSE: Duration = Duration::from_millis(1);
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;

    // WTS_PROCESS_INFO_EXW 배치
    #[repr(C)]
    struct WtsProcess {
        session_id: u32,
        pid: u32,
        name: *const u16,
        user_sid: *const c_void,
        threads: u32,
        handles: u32,
        pagefile: u32,
        peak_pagefile: u32,
        working_set: u32,
        peak_working_set: u32,
        user_time: i64,
        kernel_time: i64,
    }
    // WTS_SESSION_INFOW 배치
    #[repr(C)]
    struct WtsSession {
        id: u32,
        name: *const u16,
        state: i32,
    }
    // PROCESS_MEMORY_COUNTERS 배치
    #[repr(C)]
    #[derive(Default)]
    struct MemoryCounters {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quotas: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
    }
    #[link(name = "wtsapi32")]
    unsafe extern "system" {
        fn WTSEnumerateProcessesExW(
            server: Handle,
            level: *mut u32,
            session_id: u32,
            rows: *mut *mut WtsProcess,
            count: *mut u32,
        ) -> i32;
        fn WTSFreeMemoryExW(class: i32, memory: *mut c_void, count: u32) -> i32;
        fn WTSEnumerateSessionsW(
            server: Handle,
            reserved: u32,
            version: u32,
            rows: *mut *mut WtsSession,
            count: *mut u32,
        ) -> i32;
        fn WTSFreeMemory(memory: *mut c_void);
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn K32GetProcessMemoryInfo(
            process: Handle,
            counters: *mut MemoryCounters,
            size: u32,
        ) -> i32;
        fn CloseHandle(handle: Handle) -> i32;
    }

    // NUL 종료 UTF-16 (NULL 은 빈 문자열)
    // SAFETY: 호출자는 NULL 또는 NUL 로 끝나는 유효 버퍼를 넘긴다
    unsafe fn read_wide(text: *const u16) -> String {
        if text.is_null() {
            return String::new();
        }
        let mut length = 0usize;
        // SAFETY: NUL 이전까지만 읽음
        while unsafe { *text.add(length) } != 0 {
            length += 1;
        }
        // SAFETY: 위에서 센 길이
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, length) })
    }
    pub(super) fn list_processes() -> Result<Vec<TaskRow>, String> {
        // 1. 세션 이름
        let mut sessions: *mut WtsSession = ptr::null_mut();
        let mut session_count = 0u32;
        // SAFETY: NULL 은 로컬 서버, 출력 포인터는 호출 동안 유효
        if unsafe {
            WTSEnumerateSessionsW(ptr::null_mut(), 0, 1, &mut sessions, &mut session_count)
        } == 0
        {
            let error = Error::last_os_error();
            return Err(format!("session list failed: {error}"));
        }
        let session_names: HashMap<u32, String> = (0..session_count as usize)
            .map(|index| {
                // SAFETY: OS 가 준 개수 안의 행, 해제 전 복사
                let row = unsafe { &*sessions.add(index) };
                (row.id, unsafe { read_wide(row.name) })
            })
            .collect();
        // SAFETY: WTS 할당 버퍼 1회 해제
        unsafe { WTSFreeMemory(sessions.cast()) };

        // 2. 프로세스 행
        let mut attempt = 1;
        let (table, count) = loop {
            match read_table() {
                Ok(table) => break table,
                Err(error)
                    if error.raw_os_error() == Some(ERROR_BAD_LENGTH)
                        && attempt < LIST_ATTEMPTS =>
                {
                    attempt += 1;
                    std::thread::sleep(LIST_RETRY_PAUSE);
                }
                Err(error) => return Err(format!("process list failed: {error}")),
            }
        };
        let rows = (0..count as usize)
            .map(|index| {
                // SAFETY: OS 가 준 개수 안의 행, 해제 전 복사
                let row = unsafe { &*table.add(index) };
                // PID 0 은 이름이 비어 있음
                let name = match row.pid {
                    0 => "System Idle Process".to_string(),
                    _ => unsafe { read_wide(row.name) },
                };
                TaskRow {
                    name,
                    pid: row.pid,
                    session: session_names
                        .get(&row.session_id)
                        .cloned()
                        .unwrap_or_default(),
                    session_id: row.session_id,
                    mem_kb: u64::from(row.working_set) / 1024,
                }
            })
            .collect();
        // SAFETY: 같은 수준과 개수로 1회 해제
        unsafe { WTSFreeMemoryExW(WTS_PROCESS_INFO_LEVEL as i32, table.cast(), count) };
        Ok(rows)
    }
    // 프로세스 표 1회 조회 (받은 쪽이 해제)
    fn read_table() -> Result<(*mut WtsProcess, u32), Error> {
        #[cfg(test)]
        if let Some(code) = PLANTED_ERRORS.with_borrow_mut(Vec::pop) {
            return Err(Error::from_raw_os_error(code));
        }
        let mut level = WTS_PROCESS_INFO_LEVEL;
        let mut table: *mut WtsProcess = ptr::null_mut();
        let mut count = 0u32;
        // SAFETY: NULL 은 로컬 서버, 출력 포인터는 호출 동안 유효
        let listed = unsafe {
            WTSEnumerateProcessesExW(
                ptr::null_mut(),
                &mut level,
                WTS_ANY_SESSION,
                &mut table,
                &mut count,
            )
        };
        if listed == 0 {
            return Err(Error::last_os_error());
        }
        Ok((table, count))
    }
    // 64비트 작업 집합 (열 수 없는 프로세스는 None)
    pub(super) fn read_working_set(pid: u32) -> Option<u64> {
        // SAFETY: 인자만 받는 호출
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process.is_null() {
            return None;
        }
        let mut counters = MemoryCounters::default();
        let size = size_of::<MemoryCounters>() as u32;
        counters.size = size;
        // SAFETY: 유효 핸들과 크기가 맞는 구조체, 핸들 1회 닫기
        let read = unsafe {
            let read = K32GetProcessMemoryInfo(process, &mut counters, size);
            CloseHandle(process);
            read
        };
        (read != 0).then_some(counters.working_set as u64)
    }
}
#[cfg(not(windows))]
mod process_table {
    use super::TaskRow;

    pub(super) fn list_processes() -> Result<Vec<TaskRow>, String> {
        Err("only available on Windows".to_string())
    }
    pub(super) fn read_working_set(_pid: u32) -> Option<u64> {
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_glob_matches_case_insensitive_and_exe_stem() {
        assert!(matches_glob(&"RUST-fs*".to_lowercase(), "rust-fs-mcp.exe"));
        assert!(matches_glob("rust-fs-mcp", "rust-fs-mcp"));
        assert!(!matches_glob("node", "rust-fs-mcp.exe"));
        assert!(!matches_glob("node", "rust-fs-mcp"));
        assert!(matches_glob("r?st-*-mcp.exe", "rust-fs-mcp.exe"));
        assert!(!matches_glob("rust", "rust-fs-mcp.exe"));
    }
    #[test]
    fn max_results_out_of_range_is_rejected() {
        for limit in [0, 2001] {
            let result = handle_list_processes(&json!({ "maxResults": limit }));
            assert!(result.is_error);
            let text = result.content[0]["text"].as_str().unwrap();
            let expected = if cfg!(windows) {
                "maxResults must be between 1 and 2000"
            } else {
                "list-processes is only available on Windows"
            };
            assert!(text.contains(expected), "{text}");
        }
    }
    #[test]
    fn table_starts_with_shown_and_total_counts() {
        let rows: Vec<TaskRow> = (0..500)
            .map(|pid| TaskRow {
                name: "worker.exe".to_string(),
                pid,
                session: "Console".to_string(),
                session_id: 1,
                mem_kb: 1_024,
            })
            .collect();
        // (전체, 바이트 상한, 표시, 사유)
        for (count, room, expected, reason) in [
            (500, 1_000_000, 500, ""),
            (740, 1_000_000, 500, "; maxResults was reached"),
            (740, 5_000, 0, "; the output limit was reached"),
        ] {
            let (text, shown) = render_table(&rows, count, room);
            let head = text.lines().next().unwrap();
            assert_eq!(text.lines().count(), shown + 2);
            assert!(
                head.starts_with(&format!("{shown} of {count} processes{reason}")),
                "{head}"
            );
            assert_eq!(head.ends_with("processes"), reason.is_empty(), "{head}");
            if expected > 0 {
                assert_eq!(shown, expected);
            } else {
                assert!(shown > 100 && text.len() < room + 200, "{shown}");
            }
        }
    }
    #[test]
    fn unnamed_sessions_are_told_apart_by_id() {
        let row = |session: &str, session_id: u32| TaskRow {
            name: "app.exe".to_string(),
            pid: session_id * 4,
            session: session.to_string(),
            session_id,
            mem_kb: 8,
        };
        let (text, _) = render_table(&[row("Console", 1), row("", 2), row("", 3)], 3, 1_000);
        let rows: Vec<&str> = text.lines().skip(2).collect();
        assert_eq!(
            rows,
            [
                "4\tapp.exe\t8\tConsole",
                "8\tapp.exe\t8\tid 2",
                "12\tapp.exe\t8\tid 3"
            ]
        );
    }
    #[cfg(windows)]
    #[test]
    fn reply_text_says_when_more_processes_match() {
        let result = handle_list_processes(&json!({ "maxResults": 2 }));
        let text = result.content[0]["text"].as_str().unwrap().to_string();
        let structured = result.structured.unwrap();
        assert_eq!(structured["truncated"], true);
        assert_eq!(structured["processes"].as_array().unwrap().len(), 2);
        let head = format!("2 of {} processes; maxResults", structured["count"]);
        assert!(text.starts_with(&head), "{text}");
    }
    #[cfg(windows)]
    #[test]
    fn process_table_finds_the_current_test_process() {
        let exe = std::env::current_exe().unwrap();
        let exe_name = exe.file_name().unwrap().to_string_lossy().into_owned();
        let result = handle_list_processes(&json!({ "pids": [std::process::id()] }));
        assert!(!result.is_error, "{:?}", result.content);
        let structured = result.structured.unwrap();
        assert_eq!(structured["count"], 1);
        assert_eq!(structured["truncated"], false);
        assert_eq!(structured["processes"][0]["name"], exe_name.as_str());
        assert_eq!(structured["processes"][0]["pid"], std::process::id());
        assert!(structured["processes"][0]["memKb"].as_u64().unwrap() > 0);
        // 이름 글롭과 AND
        let stem = exe_name.strip_suffix(".exe").unwrap().to_uppercase();
        let both = handle_list_processes(&json!({ "name": stem, "pids": [std::process::id()] }));
        assert_eq!(both.structured.unwrap()["count"], 1);
        let none = handle_list_processes(&json!({ "name": "node", "pids": [std::process::id()] }));
        let none_text = none.content[0]["text"].as_str().unwrap().to_string();
        assert_eq!(none.structured.unwrap()["count"], 0);
        assert!(none_text.ends_with("0 processes"), "{none_text}");
        // 빈 이름과 이름 일부
        let blank = handle_list_processes(&json!({ "name": "", "pids": [std::process::id()] }));
        assert_eq!(blank.structured.unwrap()["count"], 1);
        let part = &exe_name[..exe_name.len() - 6];
        let partial = handle_list_processes(&json!({ "name": part, "pids": [std::process::id()] }));
        let hint = format!(
            "\n0 processes; name matches the whole image name, and these contain it: {exe_name} (send *{part}* for a part)"
        );
        let partial_text = partial.content[0]["text"].as_str().unwrap();
        assert!(partial_text.ends_with(&hint), "{partial_text}");
        assert_eq!(partial.structured.unwrap()["count"], 0);
    }
    // tasklist 실행 파일 없이도 응답 (부하 중 시간 초과와 시작 실패의 원인 제거)
    #[cfg(windows)]
    #[test]
    fn process_table_matches_system_rows_and_answers_fast() {
        let started = std::time::Instant::now();
        let rows = process_table::list_processes().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert!(rows.len() > 10);
        for (pid, name) in [(0, "System Idle Process"), (4, "System")] {
            let row = rows.iter().find(|row| row.pid == pid).unwrap();
            assert_eq!((row.name.as_str(), row.session_id), (name, 0));
            assert_eq!(row.session, "Services");
        }
        // 권한과 무관하게 작업 집합 제공
        let filled = rows.iter().filter(|row| row.mem_kb > 0).count();
        assert!(filled * 10 > rows.len() * 9, "{filled}/{}", rows.len());
    }
    #[cfg(windows)]
    #[test]
    fn a_table_that_grew_while_it_was_read_is_read_again() {
        use process_table::PLANTED_ERRORS;
        // (앞서 난 오류, 성공 여부, 남는 오류 수)
        for (errors, answers, unread) in [
            (vec![24; 19], true, 0),
            (vec![24; 25], false, 5),
            (vec![5, 5, 24], false, 1),
        ] {
            let last = errors[unread];
            PLANTED_ERRORS.set(errors);
            let result = handle_list_processes(&json!({ "pids": [std::process::id()] }));
            assert_eq!(PLANTED_ERRORS.take().len(), unread);
            assert_eq!(result.is_error, !answers, "{result:?}");
            let text = result.content[0]["text"].as_str().unwrap();
            assert_eq!(
                text.contains(&format!("os error {last}")),
                !answers,
                "{text}"
            );
        }
    }
    // 같은 512 MiB 구역을 여러 번 매핑해 4 GiB 를 넘긴 작업 집합
    #[cfg(windows)]
    #[test]
    fn working_set_above_four_gib_is_not_wrapped() {
        use std::ffi::c_void;
        const VIEW_BYTES: usize = 512 << 20;
        const VIEWS: usize = 9;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateFileMappingW(
                file: *mut c_void,
                security: *const c_void,
                protect: u32,
                size_high: u32,
                size_low: u32,
                name: *const u16,
            ) -> *mut c_void;
            fn MapViewOfFile(
                mapping: *mut c_void,
                access: u32,
                offset_high: u32,
                offset_low: u32,
                bytes: usize,
            ) -> *mut c_void;
            fn UnmapViewOfFile(view: *const c_void) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }
        // SAFETY: 페이지 파일 구역과 그 뷰, 범위 안 읽기만, 끝에서 모두 해제
        let kb = unsafe {
            let section = CreateFileMappingW(
                usize::MAX as *mut c_void,
                std::ptr::null(),
                0x04,
                0,
                VIEW_BYTES as u32,
                std::ptr::null(),
            );
            assert!(!section.is_null());
            let views: Vec<*mut c_void> = (0..VIEWS)
                .map(|_| MapViewOfFile(section, 0x04, 0, 0, VIEW_BYTES))
                .collect();
            for view in &views {
                assert!(!view.is_null());
                for offset in (0..VIEW_BYTES).step_by(4096) {
                    std::ptr::read_volatile(view.cast::<u8>().add(offset));
                }
            }
            let result = handle_list_processes(&json!({ "pids": [std::process::id()] }));
            for view in &views {
                UnmapViewOfFile(*view);
            }
            CloseHandle(section);
            result.structured.unwrap()["processes"][0]["memKb"]
                .as_u64()
                .unwrap()
        };
        assert!(kb > 4 * 1024 * 1024, "{kb}");
    }
}

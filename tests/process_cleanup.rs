//! process_cleanup.rs
//!
//! Integration tests over the real stdio server: a cancelled call, a closed stdin, and a killed server must end every process a tool started.
//! Descendants are scripts that append to a heartbeat file, so a file that stops growing proves that they are gone.
//! A stopped git command that writes to the repository must leave no lock file and no half-made change.
//!

use disk_watch::DiskWatch;
use serde_json::{Value, json};
use std::cell::Cell;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use stopwatch::{Lap, Stopwatch};

#[path = "support/disk_watch.rs"]
mod disk_watch;
#[path = "../src/core/call/budget/stopwatch.rs"]
mod stopwatch;

// 취소가 효과를 내는 시한과 자손 소멸 시한
const CANCEL_LIMIT: Duration = Duration::from_secs(1);
const GONE_LIMIT: Duration = Duration::from_secs(1);
// 종료 유예 1초와 취소 대기 0.7초의 계약
const EXIT_LIMIT: Duration = Duration::from_millis(1_900);
// 커밋이 만들어진 뒤에는 인덱스를 맞추는 git 실행까지 기다린다
const LANDED_EXIT_LIMIT: Duration = Duration::from_secs(6);
const WAIT_LIMIT: Duration = Duration::from_secs(60);
// 느린 장비의 상한, 멈추지 않은 스크립트(약 1분)보다 짧음
const CEILING: Duration = Duration::from_secs(20);
const MAX_INFLIGHT_CALLS: u64 = 64;
const MAX_WAITING_CALLS: u64 = 256;
const SLOW_GIT_ID: u64 = MAX_INFLIGHT_CALLS;

// 1. Stdio server -------------------------------------------------------------
struct Server {
    process: Child,
    input: Option<ChildStdin>,
    lines: Receiver<Value>,
}
impl Server {
    fn start() -> Self {
        Self::start_with(&[])
    }
    fn start_with(environment: &[(&str, &Path)]) -> Self {
        let mut process = Command::new(env!("CARGO_BIN_EXE_rust-fs-mcp"))
            .env("RUST_FS_MCP_CONFIG", "none")
            .envs(environment.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let output = BufReader::new(process.stdout.take().unwrap());
        let (line_tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in output.lines().map_while(Result::ok) {
                let message = serde_json::from_str(&line).unwrap();
                if line_tx.send(message).is_err() {
                    break;
                }
            }
        });
        Self {
            input: process.stdin.take(),
            process,
            lines,
        }
    }
    fn send(&mut self, message: &Value) {
        let input = self.input.as_mut().unwrap();
        input.write_all(format!("{message}\n").as_bytes()).unwrap();
        input.flush().unwrap();
    }
    fn call(&mut self, id: u64, tool: &str, arguments: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call", "params": { "name": tool, "arguments": arguments } }));
    }
    fn cancel(&mut self, id: u64) {
        self.send(&json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": { "requestId": id } }));
    }
    fn reply(&self, limit: Duration) -> Option<Value> {
        self.lines.recv_timeout(limit).ok()
    }
    fn exit_after_eof(&mut self, limit: Duration) {
        let watch = Stopwatch::start();
        drop(self.input.take());
        while self.process.try_wait().unwrap().is_none() {
            assert!(
                watch.started.elapsed() < WAIT_LIMIT,
                "server outlived its client"
            );
            thread::sleep(Duration::from_millis(5));
        }
        let lap = watch.stop();
        lap.check(lap.took, limit, CEILING);
    }
    fn kill(&mut self) {
        self.process.kill().unwrap();
        self.process.wait().unwrap();
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().ok();
        self.process.wait().ok();
    }
}

// 2. Repository with slow scripts ---------------------------------------------
struct Repo {
    dir: PathBuf,
    // 실측 박동 간격
    beat_gap: Cell<Duration>,
}
impl Repo {
    fn create(label: &str) -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rfm-cleanup-{label}-{stamp}"));
        std::fs::create_dir_all(&dir).unwrap();
        let repo = Self {
            dir,
            beat_gap: Cell::default(),
        };
        repo.git(&["init", "--quiet"]);
        for (key, value) in [
            ("user.name", "Cleanup Tester"),
            ("user.email", "cleanup@example.invalid"),
            ("core.autocrlf", "false"),
            ("maintenance.auto", "false"),
        ] {
            repo.git(&["config", key, value]);
        }
        repo.write("base.txt", "base\n");
        repo.git(&["add", "."]);
        repo.git(&["commit", "--quiet", "-m", "test: base"]);
        repo
    }
    fn git(&self, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.dir.join(name), text).unwrap();
    }
    // 자손 쉘까지 심장 박동을 남기는 스크립트 (실패한 시험이 남겨도 약 1분 뒤 종료)
    fn write_slow_script(&self, name: &str) {
        let script = "#!/bin/sh\n(i=0; while [ $((i+=1)) -lt 600 ]; do echo x >> .git/beat; sleep 0.05; done) &\nsleep 60\nwait\n";
        let path = self.dir.join(".git").join(name);
        std::fs::write(&path, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    fn beats(&self) -> u64 {
        std::fs::metadata(self.dir.join(".git/beat")).map_or(0, |meta| meta.len())
    }
    fn wait_for_beats(&self) {
        let give_up_at = Instant::now() + WAIT_LIMIT;
        let mut first_beat = None;
        while self.beats() < 10 {
            assert!(Instant::now() < give_up_at, "the slow script never started");
            if self.beats() > 0 {
                first_beat.get_or_insert_with(Instant::now);
            }
            thread::sleep(Duration::from_millis(10));
        }
        // 박동 1회 2바이트
        let beating = first_beat.map_or(Duration::ZERO, |at| at.elapsed());
        self.beat_gap.set(beating / 4);
    }
    // 측정 시작부터 마지막 박동까지의 시간 판정 (박동 간격보다 긴 침묵으로 확인)
    fn assert_silent(&self, watch: Stopwatch, limit: Duration) -> Lap {
        let quiet = Duration::from_millis(700).max(self.beat_gap.get() * 5);
        let started = watch.started;
        let mut count = self.beats();
        let mut last_beat = started;
        while last_beat.max(started).elapsed() < quiet {
            thread::sleep(Duration::from_millis(5));
            let grown = self.beats();
            if grown != count {
                count = grown;
                last_beat = Instant::now();
            }
            assert!(started.elapsed() < WAIT_LIMIT, "a descendant is alive");
        }
        let lap = watch.stop();
        lap.check(last_beat - started, limit, CEILING);
        lap
    }
    fn lock_files(&self) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut folders = vec![self.dir.join(".git")];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    folders.push(path);
                } else if path.extension().is_some_and(|kind| kind == "lock") {
                    found.push(path);
                }
            }
        }
        found
    }
    fn assert_unlocked(&self, limit: Duration) {
        let disk = DiskWatch::start(&self.dir);
        let watch = Stopwatch::start();
        while !self.lock_files().is_empty() && watch.started.elapsed() < CEILING {
            thread::sleep(Duration::from_millis(10));
        }
        let lap = watch.stop();
        assert!(self.lock_files().is_empty(), "{:?}", self.lock_files());
        lap.check(lap.took, limit + disk.stop(), CEILING);
    }
    fn head_count(&self) -> String {
        self.git(&["rev-list", "--count", "HEAD"])
            .trim()
            .to_string()
    }
    fn status(&self) -> String {
        self.git(&["status", "--porcelain"])
    }
    fn path(&self) -> String {
        self.dir.display().to_string()
    }
    fn commit_arguments(&self, files: &[&str]) -> Value {
        json!({ "path": self.path(), "message": "test: slow", "filesToStage": files })
    }
    // 비필수 clean 필터 (실패하면 git 이 원문을 그대로 씀)
    fn set_slow_filter(&self) {
        self.write_slow_script("slow-filter");
        self.write(".gitattributes", "*.secret filter=slow\n");
        self.git(&["config", "filter.slow.clean", "sh .git/slow-filter"]);
        self.git(&["add", ".gitattributes"]);
        self.git(&["commit", "--quiet", "-m", "test: attributes"]);
        self.write("a.secret", "plain secret\n");
    }
    fn set_slow_status(&self) {
        self.write_slow_script("slow-monitor");
        self.git(&["config", "core.fsmonitor", ".git/slow-monitor"]);
    }
}
impl Drop for Repo {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.dir).ok();
    }
}

// 3. Reads --------------------------------------------------------------------
#[test]
fn cancelled_git_read_ends_its_descendants() {
    let repo = Repo::create("read");
    repo.set_slow_status();
    let mut server = Server::start();
    server.call(1, "show-git-status", json!({ "path": repo.path() }));
    repo.wait_for_beats();
    server.cancel(1);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
    // 취소된 호출은 무응답, 서버는 계속 응답
    server.send(&json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }));
    assert_eq!(server.reply(WAIT_LIMIT).unwrap()["id"], 2);
}
#[test]
fn git_descendants_end_with_a_closed_stdin() {
    let repo = Repo::create("eof");
    repo.set_slow_status();
    let mut server = Server::start();
    server.call(1, "show-git-status", json!({ "path": repo.path() }));
    repo.wait_for_beats();
    server.exit_after_eof(EXIT_LIMIT);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
}
#[test]
fn git_descendants_end_with_a_killed_server() {
    let repo = Repo::create("kill");
    repo.set_slow_status();
    let mut server = Server::start();
    server.call(1, "show-git-status", json!({ "path": repo.path() }));
    repo.wait_for_beats();
    server.kill();
    repo.assert_silent(Stopwatch::start(), GONE_LIMIT);
}

// 4. Repository changes -------------------------------------------------------
#[test]
fn cancelled_commit_in_a_hook_is_undone_without_locks() {
    let repo = Repo::create("hook");
    repo.write_slow_script("hooks/pre-commit");
    repo.write("new.txt", "new\n");
    let before = repo.status();
    let mut server = Server::start();
    server.call(1, "commit-git-staged", repo.commit_arguments(&["new.txt"]));
    repo.wait_for_beats();
    assert!(!repo.lock_files().is_empty());
    server.cancel(1);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
    repo.assert_unlocked(GONE_LIMIT);
    assert_eq!(repo.head_count(), "1");
    assert_eq!(repo.status(), before);

    // 같은 저장소의 다음 커밋
    std::fs::remove_file(repo.dir.join(".git/hooks/pre-commit")).unwrap();
    server.call(2, "commit-git-staged", repo.commit_arguments(&["new.txt"]));
    let reply = server.reply(WAIT_LIMIT).unwrap();
    assert_eq!(reply["result"]["isError"], Value::Null, "{reply}");
    assert_eq!(repo.head_count(), "2");
}
#[test]
fn cancelled_commit_after_it_landed_keeps_the_commit() {
    let repo = Repo::create("landed");
    repo.write_slow_script("hooks/post-commit");
    repo.write("new.txt", "new\n");
    let mut server = Server::start();
    server.call(1, "commit-git-staged", repo.commit_arguments(&["new.txt"]));
    repo.wait_for_beats();
    server.cancel(1);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
    repo.assert_unlocked(GONE_LIMIT);
    assert_eq!(repo.head_count(), "2");
    assert_eq!(repo.status(), "");
}
#[test]
fn stop_after_the_branch_moved_leaves_a_complete_commit() {
    for ending in ["cancel", "eof"] {
        for is_merge in [false, true] {
            let repo = Repo::create(&format!("moved-{ending}-{is_merge}"));
            let mut arguments = repo.commit_arguments(&["base.txt", "new.txt"]);
            if is_merge {
                repo.git(&["checkout", "--quiet", "-b", "side"]);
                repo.git(&["commit", "--quiet", "--allow-empty", "-m", "test: side"]);
                repo.git(&["checkout", "--quiet", "-"]);
                repo.git(&["merge", "--quiet", "--no-commit", "--no-ff", "side"]);
                arguments = json!({ "path": repo.path(), "message": "test: slow" });
            } else {
                repo.write("base.txt", "changed\n");
                repo.write("new.txt", "new\n");
            }
            // 브랜치가 움직인 뒤에만 멈추는 훅
            repo.write_slow_script("slow-hook");
            repo.write_slow_script("hooks/reference-transaction");
            let hook = "#!/bin/sh\n[ \"$1\" = committed ] && exec sh .git/slow-hook\nexit 0\n";
            repo.write(".git/hooks/reference-transaction", hook);

            let mut server = Server::start();
            server.call(1, "commit-git-staged", arguments);
            repo.wait_for_beats();
            if ending == "eof" {
                server.exit_after_eof(LANDED_EXIT_LIMIT);
            } else {
                server.cancel(1);
            }
            repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
            let is_unfinished =
                || repo.dir.join(".git/MERGE_HEAD").exists() || !repo.status().is_empty();
            let give_up_at = Instant::now() + CEILING;
            while is_unfinished() && Instant::now() < give_up_at {
                thread::sleep(Duration::from_millis(50));
            }
            assert!(!is_unfinished(), "{ending} {is_merge}: {}", repo.status());
            repo.assert_unlocked(GONE_LIMIT);
            assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "test: slow\n");
        }
    }
}
// 브랜치 이동 뒤 인덱스를 쓰지 못하고 멈추는 훅 (rival: 그 사이 남이 하는 일)
fn lose_index_after_the_branch_moved(repo: &Repo, rival: &str) {
    repo.write_slow_script("slow-hook");
    repo.write_slow_script("hooks/reference-transaction");
    let hook = format!(
        "#!/bin/sh\n[ \"$1\" = committed ] || exit 0\nunset GIT_INDEX_FILE\nrm -f .git/index.lock\n{rival}\nexec sh .git/slow-hook\n"
    );
    repo.write(".git/hooks/reference-transaction", &hook);
}
#[test]
fn a_name_staged_after_the_branch_moved_stays_and_the_rest_is_repaired() {
    let repo = Repo::create("rival");
    repo.write("two.txt", "one\n");
    repo.git(&["add", "."]);
    repo.git(&["commit", "--quiet", "-m", "test: two names"]);
    repo.write("rival.txt", "staged by another\n");
    let object = repo.git(&["hash-object", "-w", "rival.txt"]);
    let object = object.trim();
    std::fs::remove_file(repo.dir.join("rival.txt")).unwrap();
    repo.write("base.txt", "changed\n");
    repo.write("two.txt", "changed\n");
    let rival = format!("git update-index --cacheinfo 100644,{object},base.txt");
    lose_index_after_the_branch_moved(&repo, &rival);

    let mut server = Server::start();
    server.call(
        1,
        "commit-git-staged",
        repo.commit_arguments(&["base.txt", "two.txt"]),
    );
    repo.wait_for_beats();
    server.cancel(1);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
    let behind = || repo.git(&["diff", "--cached", "--name-only"]);
    let give_up_at = Instant::now() + CEILING;
    while behind() != "base.txt\n" && Instant::now() < give_up_at {
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(behind(), "base.txt\n");
    let staged = repo.git(&["ls-files", "-s", "base.txt"]);
    assert!(staged.contains(object), "{staged}");
    assert_eq!(repo.git(&["log", "-1", "--format=%s"]), "test: slow\n");
}
#[test]
fn a_repaired_index_equals_that_of_an_uncut_commit() {
    let long_names: Vec<String> = (0..600)
        .map(|index| format!("sub/many/generated-file-with-a-long-name-{index:05}.txt"))
        .collect();
    for amend in [false, true] {
        let [uncut, cut] = ["uncut", "cut"].map(|label| {
            let repo = Repo::create(label);
            repo.git(&["config", "core.fileMode", "false"]);
            std::fs::create_dir_all(repo.dir.join("sub/many")).unwrap();
            std::fs::create_dir_all(repo.dir.join("sub/swap")).unwrap();
            for name in [
                "run.sh",
                "gone.txt",
                "한글 이름.txt",
                "swap/a.txt",
                "kept.txt",
            ] {
                repo.write(&format!("sub/{name}"), "one\n");
            }
            for name in &long_names {
                repo.write(name, "one\n");
            }
            repo.git(&["add", "."]);
            repo.git(&["commit", "--quiet", "-m", "test: names"]);

            // 충돌, 실행 권한, 삭제, 폴더를 대신한 파일, 새 파일
            let object = repo.git(&["rev-parse", "HEAD:base.txt"]);
            let object = object.trim();
            let info =
                format!("100644 {object} 2\tsub/fight.txt\n100644 {object} 3\tsub/fight.txt\n");
            repo.write(".git/stages", &info);
            repo.git(&[
                "-c",
                "alias.stage=!git update-index --index-info < .git/stages",
                "stage",
            ]);
            repo.git(&["update-index", "--chmod=+x", "sub/run.sh"]);
            std::fs::remove_file(repo.dir.join("sub/gone.txt")).unwrap();
            std::fs::remove_dir_all(repo.dir.join("sub/swap")).unwrap();
            for name in [
                "run.sh",
                "한글 이름.txt",
                "swap",
                "fight.txt",
                "new one.txt",
            ] {
                repo.write(&format!("sub/{name}"), "two\n");
            }
            repo.write("sub/empty.txt", "");
            for name in &long_names {
                repo.write(name, "two\n");
            }
            // 이름을 대지 않은 staged 항목
            repo.write("sub/kept.txt", "staged\n");
            repo.git(&["add", "sub/kept.txt"]);
            repo
        });
        lose_index_after_the_branch_moved(&cut, "");
        let index = |repo: &Repo| (repo.git(&["ls-files", "-s"]), repo.status());
        let arguments = |repo: &Repo| {
            let mut files = vec![
                "run.sh",
                "gone.txt",
                "한글 이름.txt",
                "swap",
                "fight.txt",
                "new one.txt",
                "empty.txt",
            ];
            files.extend(
                long_names
                    .iter()
                    .map(|name| name.trim_start_matches("sub/")),
            );
            json!({ "path": repo.dir.join("sub").display().to_string(), "message": "test: slow", "filesToStage": files, "amend": amend })
        };

        let mut server = Server::start();
        server.call(1, "commit-git-staged", arguments(&uncut));
        let reply = server.reply(WAIT_LIMIT).unwrap();
        assert_eq!(reply["result"]["isError"], Value::Null, "{reply}");
        let expected = index(&uncut);
        assert!(expected.0.contains("100755 "), "{}", expected.0);

        server.call(2, "commit-git-staged", arguments(&cut));
        cut.wait_for_beats();
        server.cancel(2);
        cut.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
        let give_up_at = Instant::now() + CEILING;
        while index(&cut) != expected && Instant::now() < give_up_at {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(index(&cut), expected, "amend {amend}");
        cut.assert_unlocked(GONE_LIMIT);
    }
}
#[test]
fn cancel_in_a_clean_filter_never_stores_unfiltered_content() {
    for (tool, label) in [
        ("stage-git-changes", "add"),
        ("commit-git-staged", "filter-commit"),
    ] {
        let repo = Repo::create(label);
        repo.set_slow_filter();
        let before = repo.status();
        let arguments = if tool == "stage-git-changes" {
            json!({ "path": repo.path(), "paths": ["a.secret"] })
        } else {
            repo.commit_arguments(&["a.secret"])
        };
        let mut server = Server::start();
        server.call(1, tool, arguments);
        repo.wait_for_beats();
        server.cancel(1);
        repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
        repo.assert_unlocked(GONE_LIMIT);
        assert_eq!(repo.head_count(), "2", "{tool}");
        assert_eq!(repo.status(), before, "{tool}");
        // 인덱스를 쓰는 다음 명령
        repo.write("plain.txt", "plain\n");
        repo.git(&["add", "plain.txt"]);
    }
}
#[test]
fn killed_server_leaves_neither_locks_nor_descendants() {
    for tool in ["commit-git-staged", "stage-git-changes"] {
        let repo = Repo::create(tool);
        let before = if tool == "stage-git-changes" {
            repo.set_slow_filter();
            repo.status()
        } else {
            repo.write_slow_script("hooks/pre-commit");
            repo.write("base.txt", "changed\n");
            repo.status()
        };
        let heads = repo.head_count();
        let arguments = if tool == "stage-git-changes" {
            json!({ "path": repo.path(), "paths": ["a.secret"] })
        } else {
            repo.commit_arguments(&["base.txt"])
        };
        let mut server = Server::start();
        server.call(1, tool, arguments);
        repo.wait_for_beats();
        server.kill();
        repo.assert_silent(Stopwatch::start(), GONE_LIMIT);
        repo.assert_unlocked(GONE_LIMIT);
        assert_eq!(repo.head_count(), heads, "{tool}");
        assert_eq!(repo.status(), before, "{tool}");
    }
}
#[test]
fn foreign_lock_survives_a_cancelled_call() {
    let repo = Repo::create("foreign");
    repo.write_slow_script("hooks/pre-commit");
    repo.write("base.txt", "changed\n");
    let foreign = repo.dir.join(".git/refs/heads/other.lock");
    let mut server = Server::start();
    server.call(1, "commit-git-staged", repo.commit_arguments(&["base.txt"]));
    repo.wait_for_beats();
    std::fs::write(&foreign, "").unwrap();
    server.cancel(1);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
    assert_eq!(repo.lock_files(), [foreign]);
}

// 5. Full server --------------------------------------------------------------
// 응답 없는 주소를 기다리는 호출로 자리를 채우고 마지막 자리는 느린 git 호출
fn fill_server(repo: &Repo) -> (Server, TcpListener) {
    repo.set_slow_status();
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", silent.local_addr().unwrap());
    let mut server = Server::start();
    for id in 1..MAX_INFLIGHT_CALLS {
        server.call(
            id,
            "fetch-page-text",
            json!({ "url": url, "timeoutMs": 300_000 }),
        );
    }
    server.call(
        SLOW_GIT_ID,
        "show-git-status",
        json!({ "path": repo.path() }),
    );
    repo.wait_for_beats();
    (server, silent)
}
fn quick_query() -> Value {
    json!({ "path": ":memory:", "sql": "SELECT 41 + 1 AS answer" })
}
#[test]
fn full_server_hears_a_cancel_and_serves_the_waiting_call() {
    let repo = Repo::create("full-cancel");
    let (mut server, _silent) = fill_server(&repo);
    server.call(100, "run-sqlite-sql", quick_query());
    server.call(101, "run-sqlite-sql", quick_query());
    assert!(server.reply(Duration::from_millis(300)).is_none());
    // 대기 중 취소된 호출은 실행되지 않음
    server.cancel(100);
    server.cancel(SLOW_GIT_ID);
    let watch = Stopwatch::start();
    let reply = server.reply(WAIT_LIMIT).unwrap();
    let elapsed = watch.started.elapsed();
    assert_eq!(reply["id"], 101, "{reply}");
    assert!(reply.to_string().contains("42"), "{reply}");
    let lap = repo.assert_silent(watch, CANCEL_LIMIT);
    lap.check(elapsed, CANCEL_LIMIT, CEILING);
    assert!(server.reply(Duration::ZERO).is_none());
}
#[test]
fn full_server_exits_after_a_closed_stdin() {
    let repo = Repo::create("full-eof");
    let (mut server, _silent) = fill_server(&repo);
    // 시작 전 쓰기 도구는 종료를 붙잡지 않음
    server.call(
        100,
        "stage-git-changes",
        json!({ "path": repo.path(), "paths": ["base.txt"] }),
    );
    server.exit_after_eof(EXIT_LIMIT);
    repo.assert_silent(Stopwatch::start(), CANCEL_LIMIT);
}
#[test]
fn calls_past_the_waiting_queue_are_refused_at_once() {
    let repo = Repo::create("full-refuse");
    let (mut server, _silent) = fill_server(&repo);
    for id in 0..MAX_WAITING_CALLS {
        server.call(1_000 + id, "run-sqlite-sql", quick_query());
    }
    server.call(5_000, "run-sqlite-sql", quick_query());
    let reply = server.reply(WAIT_LIMIT).unwrap();
    assert_eq!(reply["id"], 5_000, "{reply}");
    assert_eq!(reply["error"]["code"], -32000, "{reply}");
    // 대기 호출은 자리가 나면 모두 응답
    server.cancel(SLOW_GIT_ID);
    let mut answered: Vec<u64> = (0..MAX_WAITING_CALLS)
        .map(|_| server.reply(WAIT_LIMIT).unwrap()["id"].as_u64().unwrap())
        .collect();
    answered.sort_unstable();
    let expected: Vec<u64> = (1_000..1_000 + MAX_WAITING_CALLS).collect();
    assert_eq!(answered, expected);
}

// 6. ast-grep -----------------------------------------------------------------
#[cfg(windows)]
#[test]
fn stopped_ast_grep_call_leaves_no_process() {
    let Some(program) = find_ast_grep() else {
        eprintln!("skipped: no ast-grep.exe on PATH");
        return;
    };
    let repo = Repo::create("ast");
    // 이 테스트만 쓰는 실행 파일 (실행 중에는 쓰기로 열리지 않음)
    let image = repo.dir.join("ag.exe");
    std::fs::copy(program, &image).unwrap();
    let is_running = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open(&image)
            .is_err()
    };
    let assert_gone = |ending: &str, limit: Duration| {
        let watch = Stopwatch::start();
        while is_running() && watch.started.elapsed() < CEILING {
            thread::sleep(Duration::from_millis(10));
        }
        let lap = watch.stop();
        assert!(!is_running(), "{ending}: still running");
        lap.check(lap.took, limit, CEILING);
    };
    let block = "function f(a) { return g(a, [1, 2, { b: a.c?.d(1) }]); }\n";
    repo.write("small.ts", block);
    repo.write("slow.ts", &block.repeat(30_000));
    let arguments = |name: &str, timeout_ms: u64| {
        json!({ "items": [{
            "file_path": repo.dir.join(name).display().to_string(), "mode": "ast", "pattern": "zzz($$$A)",
            "replacement": "y()", "dryRun": true, "timeout_ms": timeout_ms
        }] })
    };
    // 느린 장비에서 실행 파일이 뜨기 전에 지난 기한은 더 길게 재구성
    let mut has_timed_out = false;
    for (ending, timeout_ms) in [
        ("cancel", 600_000),
        ("timeout", 400),
        ("timeout", 1_600),
        ("timeout", 6_400),
        ("eof", 600_000),
        ("kill", 600_000),
    ] {
        if ending == "timeout" && has_timed_out {
            continue;
        }
        let mut server = Server::start_with(&[("RUST_FS_MCP_AST_GREP", image.as_path())]);
        // 버전 확인 실행을 먼저 끝냄
        server.call(1, "replace-pattern-in-files", arguments("small.ts", 60_000));
        assert_eq!(server.reply(WAIT_LIMIT).unwrap()["id"], 1);
        assert_gone(ending, GONE_LIMIT);

        let watch = Stopwatch::start();
        server.call(
            2,
            "replace-pattern-in-files",
            arguments("slow.ts", timeout_ms),
        );
        let mut reply = None;
        while reply.is_none() && !is_running() {
            assert!(
                watch.started.elapsed() < WAIT_LIMIT,
                "{ending}: never started"
            );
            reply = server.reply(Duration::from_millis(5));
        }
        let has_started = reply.is_none();
        match ending {
            "cancel" => server.cancel(2),
            "kill" => server.kill(),
            "eof" => server.exit_after_eof(EXIT_LIMIT),
            _ => {
                let reply = reply.or_else(|| server.reply(WAIT_LIMIT)).unwrap();
                let elapsed = watch.started.elapsed();
                assert!(reply.to_string().contains("timed out"), "{reply}");
                let limit = Duration::from_millis(timeout_ms) + CANCEL_LIMIT;
                watch.stop().check(elapsed, limit, CEILING);
                has_timed_out = has_started;
            }
        }
        assert_gone(ending, CANCEL_LIMIT);
        assert!(has_started || ending == "timeout", "{ending}: early reply");
    }
    assert!(
        has_timed_out,
        "ast-grep never started before its time limit"
    );
}
#[cfg(windows)]
fn find_ast_grep() -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join("ast-grep.exe"))
        .find(|candidate| candidate.is_file())
}

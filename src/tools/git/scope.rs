//! scope.rs
//! tools::git::scope
//!
//! The requested folder of a git call and the path names read from it.
//! Names are relative to that folder, an existing name is taken literally, and long lists reach git through a pathspec file.
//! Calls of this server that change the same work tree take turns, since git refuses a second one while the index is locked.
//! A call that waited past the limit is refused, since what it stages would land in a commit whose hook still runs.
//!

use super::repo::{Repository, git_args, locate_repo, run_git};
use crate::core::cancel::current_cancel_flag;
use crate::core::config::ensure_path_allowed;
use crate::core::external::{
    ExternalTool, MAX_PIPE_BYTES, ToolOutput, run_external, run_git_change,
};
use crate::core::process::tree::{ChangeKind, GitChange};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::{File, canonicalize, remove_file, symlink_metadata};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

const LITERAL: &str = ":(literal)";
// 명령행 인자 길이 상한 (Windows 명령행 한도 32,767자)
pub(super) const NAMES_ON_ARGV_MAX: usize = 24_000;
// 앞선 변경을 기다리는 한도 (넘으면 거절)
const TURN_LIMIT: Duration = Duration::from_secs(30);
const CANCEL_POLL: Duration = Duration::from_millis(50);

// 1. Requested folder ---------------------------------------------------------
pub(super) struct GitScope {
    pub(super) worktree: PathBuf,
    // git 실행 폴더 (요청 경로가 파일이면 그 부모)
    pub(super) folder: PathBuf,
    // 요청 경로 자신의 pathspec
    pub(super) own_spec: String,
    // 작업 트리 기준 폴더 이름들
    prefix: Vec<String>,
    // 떨어진 작업 트리를 여는 전역 옵션과 그 저장소의 요청 폴더 (읽기 전용)
    detached: Option<([String; 2], PathBuf)>,
    // 파일로 바로 읽을 수 있는 저장소
    pub(super) is_plain: bool,
    // 쓰기 도구의 순번 (scope 와 함께 반납)
    _turn: Option<ChangeTurn>,
}
impl GitScope {
    pub(super) fn is_root(&self) -> bool {
        self.prefix.is_empty()
    }
    // 이 저장소를 여는 전역 옵션까지 붙인 명령
    pub(super) fn command(&self, parts: &[&str]) -> Vec<String> {
        let globals = self.detached.iter().flat_map(|(globals, _)| globals);
        globals.cloned().chain(git_args(parts)).collect()
    }
    // 응답의 저장소 위치 (떨어진 작업 트리는 요청 폴더와 함께)
    pub(super) fn location(&self) -> Value {
        let worktree = self.worktree.display().to_string();
        match &self.detached {
            Some((_, folder)) => {
                json!({ "path": folder.display().to_string(), "workTree": worktree })
            }
            None => json!({ "path": worktree }),
        }
    }
    // 이름의 작업 트리 기준 경로 (어휘 해석, 작업 트리 밖은 None)
    pub(super) fn root_name(&self, name: &str) -> Option<String> {
        join_name(&self.worktree, &self.prefix, name)
    }
    // Turn the caller's names into pathspecs; range is the diff range whose names also count as known.
    pub(super) fn resolve_names(
        &self,
        names: &[String],
        range: &[String],
    ) -> Result<Vec<String>, String> {
        // 1. 디스크에 있는 이름
        let has_wildcard = |name: &str| name.starts_with(':') || name.contains(['*', '?', '[']);
        let mut specs = names.to_vec();
        let mut missing = Vec::new();
        for (index, name) in names.iter().enumerate() {
            if symlink_metadata(self.folder.join(name)).is_err() {
                missing.push(index);
            } else if has_wildcard(name) {
                specs[index] = format!("{LITERAL}{name}");
            }
        }
        missing.retain(|&index| !self.is_root() || has_wildcard(&names[index]));
        if missing.is_empty() {
            return Ok(specs);
        }

        // 2. git이 아는 이름 (삭제된 파일 판별)
        let tracked = self.tracked_names(range)?;
        let is_known = |name: &str| {
            let folder = format!("{name}/");
            tracked.contains(name)
                || tracked
                    .range(folder.clone()..)
                    .next()
                    .is_some_and(|next| next.starts_with(&folder))
        };
        let mut misplaced = Vec::new();
        for index in missing {
            let name = &names[index];
            let here = self.root_name(name);
            if here.as_deref().is_some_and(is_known) {
                if has_wildcard(name) {
                    specs[index] = format!("{LITERAL}{name}");
                }
                continue;
            }
            // 와일드카드와 절대 경로는 git이 판정
            if self.is_root() || has_wildcard(name) || Path::new(name).is_absolute() {
                continue;
            }
            let Some(at_root) = join_name(&self.worktree, &[], name) else {
                continue;
            };
            if symlink_metadata(self.worktree.join(&at_root)).is_ok() || is_known(&at_root) {
                misplaced.push(format!(
                    "'{name}' ({} does not exist, {at_root} does)",
                    here.unwrap_or_else(|| "outside the repository".to_string())
                ));
            }
        }
        if misplaced.is_empty() {
            return Ok(specs);
        }
        Err(self.misplaced_error(&misplaced))
    }
    pub(super) fn misplaced_error(&self, misplaced: &[String]) -> String {
        let shown = misplaced.iter().take(5).cloned().collect::<Vec<_>>();
        let more = match misplaced.len() - shown.len() {
            0 => String::new(),
            rest => format!(" and {rest} more"),
        };
        format!(
            "Relative names are read from the requested folder {}, not from the repository root {}: {}{more}. For the root files set path to {}; for files of the folder correct the names. Nothing was changed.",
            self.prefix.join("/"),
            self.worktree.display(),
            shown.join(", "),
            self.worktree.display()
        )
    }
    // 인덱스, HEAD, 비교 범위의 이름 (작업 트리 기준)
    fn tracked_names(&self, range: &[String]) -> Result<BTreeSet<String>, String> {
        let listing = run_git(
            &self.worktree,
            &self.command(&["ls-files", "-z", "--with-tree=HEAD"]),
        )
        // 첫 커밋 전 저장소
        .or_else(|_| run_git(&self.worktree, &self.command(&["ls-files", "-z"])))?;
        let listed = listing.split_terminator('\0').map(str::to_string);
        let mut names: BTreeSet<String> = listed.collect();
        if !range.is_empty() {
            let mut command = self.command(&["diff", "--name-only", "--no-renames", "-z"]);
            command.extend(range.iter().cloned());
            command.push("--".to_string());
            let changed = run_git(&self.worktree, &command)?;
            names.extend(changed.split_terminator('\0').map(str::to_string));
        }
        Ok(names)
    }
    // Run a git command that takes the pathspecs (change when it writes to the repository), through a pathspec file once the list is too long for argv.
    pub(super) fn run_on_names(
        &self,
        mut command: Vec<String>,
        specs: &[String],
        change: Option<ChangeKind>,
    ) -> Result<ToolOutput, String> {
        let mut list_file = None;
        if !specs.is_empty() && names_length(&command) + names_length(specs) > NAMES_ON_ARGV_MAX {
            let list = TempFile::create(&specs.join("\0"))
                .map_err(|error| format!("Failed to write the path list for git: {error}"))?;
            command.push(format!("--pathspec-from-file={}", list.0.display()));
            command.push("--pathspec-file-nul".to_string());
            list_file = Some(list);
        } else if !specs.is_empty() {
            command.push("--".to_string());
            command.extend(specs.iter().cloned());
        }
        let timeout_ms = super::repo::GIT_TIMEOUT_MS;
        let output = match change {
            Some(kind) => {
                let worktree = self.worktree.clone();
                let change = GitChange { worktree, kind };
                run_git_change(&command, &self.folder, timeout_ms, change)
            }
            None => run_external(
                ExternalTool::Git,
                &command,
                Some(&self.folder),
                Some(timeout_ms),
            ),
        };
        drop(list_file);
        output
    }
    // Run a read command without --pathspec-from-file on the pathspecs, in several runs once the list is too long for argv.
    pub(super) fn read_on_names(
        &self,
        command: &[&str],
        specs: &[String],
    ) -> Result<String, String> {
        // 제외 같은 매직 이름은 모든 묶음에 적용
        let (shared, plain): (Vec<String>, Vec<String>) = specs
            .iter()
            .cloned()
            .partition(|spec| spec.starts_with(':') && !spec.starts_with(LITERAL));
        let taken = names_length(&git_args(command)) + names_length(&shared);
        let mut groups = split_for_argv(&plain, NAMES_ON_ARGV_MAX.saturating_sub(taken));
        if groups.is_empty() {
            groups.push(&[]);
        }
        let mut listing = String::new();
        for group in groups {
            let names = [group, &shared].concat();
            let output = self.run_on_names(git_args(command), &names, None)?;
            if let Some(error) = failure_text(&output) {
                return Err(error);
            }
            if output.stdout_capped {
                return Err("the git listing was too long to read".to_string());
            }
            listing.push_str(&output.stdout);
        }
        Ok(listing)
    }
}
// 쓰기 도구의 범위 (떨어진 작업 트리는 거부)
pub(super) fn open_scope(args: &Value) -> Result<GitScope, String> {
    let repository = locate_repo(args)?;
    if let Some(git_dir) = &repository.detached_git_dir {
        return Err(format!(
            "Cannot open the git repository at {} for writing: its work tree {} does not lead back to {git_dir} (core.worktree or GIT_WORK_TREE points elsewhere); show-git-status, show-git-diff, and show-git-revision can read it",
            repository.folder.display(),
            repository.worktree.display()
        ));
    }
    let turn = ChangeTurn::take(&repository.worktree, TURN_LIMIT)?;
    build_scope(args, repository, Some(turn))
}
pub(super) fn open_read_scope(args: &Value) -> Result<GitScope, String> {
    build_scope(args, locate_repo(args)?, None)
}
fn build_scope(
    args: &Value,
    repository: Repository,
    turn: Option<ChangeTurn>,
) -> Result<GitScope, String> {
    let is_plain = repository.is_plain;
    let worktree = repository.worktree;
    let detached = repository.detached_git_dir.map(|git_dir| {
        let globals = [
            format!("--git-dir={git_dir}"),
            format!("--work-tree={}", worktree.display()),
        ];
        (globals, repository.folder)
    });
    let requested = args.get("path").and_then(Value::as_str).unwrap_or_default();
    let requested = ensure_path_allowed(requested)?;

    // 1. 파일 경로는 부모 폴더와 자기 이름
    let own_file = requested.file_name().filter(|_| requested.is_file());
    let (folder, own_spec) = match (own_file, requested.parent()) {
        (Some(name), Some(parent)) => (
            parent.to_path_buf(),
            format!("{LITERAL}{}", name.to_string_lossy()),
        ),
        _ => (requested.clone(), ".".to_string()),
    };

    // 2. 작업 트리 기준 위치 (core.worktree 로 떨어진 폴더는 루트에서 실행)
    let (Ok(real_root), Ok(real_folder)) = (canonicalize(&worktree), canonicalize(&folder)) else {
        return Err(format!("Cannot resolve the folder {}", folder.display()));
    };
    let Ok(inside) = real_folder.strip_prefix(&real_root) else {
        return Ok(GitScope {
            folder: worktree.clone(),
            worktree,
            own_spec,
            prefix: Vec::new(),
            detached,
            is_plain,
            _turn: turn,
        });
    };
    let prefix = inside
        .iter()
        .map(|part| part.to_string_lossy().into_owned())
        .collect();
    Ok(GitScope {
        worktree,
        folder,
        own_spec,
        prefix,
        detached,
        is_plain,
        _turn: turn,
    })
}
// 서버가 지금 바꾸고 있는 작업 트리
static CHANGING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static TURN_ENDED: Condvar = Condvar::new();
struct ChangeTurn(PathBuf);
impl ChangeTurn {
    fn take(worktree: &Path, limit: Duration) -> Result<Self, String> {
        let give_up_at = Instant::now() + limit;
        let cancel = current_cancel_flag();
        let mut changing = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
        while changing.contains(worktree) {
            if cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed))
            {
                return Err("git was cancelled".to_string());
            }
            if Instant::now() >= give_up_at {
                return Err(format!(
                    "Another change of the work tree {} by this server is still running after a wait of {} seconds. Nothing was changed; call again once it has ended",
                    worktree.display(),
                    limit.as_secs()
                ));
            }
            let waited = TURN_ENDED.wait_timeout(changing, CANCEL_POLL);
            changing = waited.unwrap_or_else(PoisonError::into_inner).0;
        }
        changing.insert(worktree.to_path_buf());
        Ok(Self(worktree.to_path_buf()))
    }
}
impl Drop for ChangeTurn {
    fn drop(&mut self) {
        let mut changing = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
        changing.remove(&self.0);
        TURN_ENDED.notify_all();
    }
}
// 2. Name helpers -------------------------------------------------------------
fn join_name(worktree: &Path, prefix: &[String], name: &str) -> Option<String> {
    let name = if cfg!(windows) {
        name.replace('\\', "/")
    } else {
        name.to_string()
    };
    let path = Path::new(&name);
    let (mut parts, path) = if path.is_absolute() {
        (Vec::new(), path.strip_prefix(worktree).ok()?)
    } else {
        (prefix.to_vec(), path)
    };
    for component in path.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::Prefix(_) | Component::RootDir => return None,
        }
    }
    Some(parts.join("/"))
}
pub(super) fn names_length(names: &[String]) -> usize {
    names
        .iter()
        .map(|name| name.encode_utf16().count() + 3)
        .sum()
}
// 명령행 길이 안에 드는 묶음 (한도보다 긴 이름은 혼자)
pub(super) fn split_for_argv(names: &[String], room: usize) -> Vec<&[String]> {
    let mut groups = Vec::new();
    let mut start = 0;
    let mut length = 0;
    for (index, name) in names.iter().enumerate() {
        let added = names_length(std::slice::from_ref(name));
        if index > start && length + added > room {
            groups.push(&names[start..index]);
            start = index;
            length = 0;
        }
        length += added;
    }
    if start < names.len() {
        groups.push(&names[start..]);
    }
    groups
}
// git diff has no --pathspec-from-file, so a list past the Windows command line limit is refused by size.
pub(super) fn check_argv_names(names: &[String]) -> Result<(), String> {
    let length = names_length(names);
    if cfg!(windows) && length > NAMES_ON_ARGV_MAX {
        return Err(format!(
            "paths is too long for one git diff ({} names, {length} characters, limit {NAMES_ON_ARGV_MAX}): name a folder or split the call",
            names.len()
        ));
    }
    Ok(())
}
// None when git exited 0, else its message.
pub(super) fn failure_text(output: &ToolOutput) -> Option<String> {
    if output.status_code == Some(0) {
        return None;
    }
    if output.stdout_capped {
        return Some(format!(
            "git was stopped after {} MiB of output",
            MAX_PIPE_BYTES / (1024 * 1024)
        ));
    }
    let detail = match output.stderr.trim() {
        "" => output.stdout.trim(),
        stderr => stderr,
    };
    Some(format!(
        "git failed (code {:?}): {}",
        output.status_code,
        name_tool_options(detail)
    ))
}
// 도구에 없는 git 옵션 안내를 도구 인자로 교체
fn name_tool_options(detail: &str) -> String {
    detail
        .lines()
        .filter(|line| !line.starts_with("hint: Disable this message with"))
        .map(|line| match line {
            "hint: Use -f if you really want to add them." => {
                "hint: stage-git-changes with force: true adds them"
            }
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n")
}
// git 에 넘기는 임시 파일 (drop 시 삭제)
pub(super) struct TempFile(pub(super) PathBuf);
impl TempFile {
    pub(super) fn create(text: &str) -> std::io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "rust-fs-mcp-git-{}-{stamp}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut file = File::create_new(&path)?;
        let created = Self(path);
        file.write_all(text.as_bytes())?;
        Ok(created)
    }
}
impl Drop for TempFile {
    fn drop(&mut self) {
        // 남은 임시 파일은 다음 호출에 영향 없음
        let _ = remove_file(&self.0);
    }
}
#[cfg(test)]
pub(super) fn temp_repo_with_subfolder(prefix: &str) -> PathBuf {
    let dir = super::repo::temp_repo(prefix);
    for (key, value) in [
        ("user.name", "Scope Tester"),
        ("user.email", "scope@example.invalid"),
        ("core.autocrlf", "false"),
    ] {
        run_git(&dir, &git_args(&["config", key, value])).unwrap();
    }
    std::fs::create_dir_all(dir.join("s")).unwrap();
    for name in ["base.txt", "both.txt", "s/both.txt", "s/a.txt"] {
        std::fs::write(dir.join(name), "one\n").unwrap();
    }
    run_git(&dir, &git_args(&["add", "."])).unwrap();
    run_git(&dir, &git_args(&["commit", "-m", "test: base"])).unwrap();
    dir
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn resolve(dir: &Path, names: &[&str]) -> Result<Vec<String>, String> {
        let scope = open_scope(&json!({ "path": dir.display().to_string() }))?;
        scope.resolve_names(&git_args(names), &[])
    }
    #[test]
    fn names_are_read_from_the_requested_folder() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-scope-names");
        let sub = dir.join("s");
        assert_eq!(resolve(&sub, &["both.txt"]).unwrap(), ["both.txt"]);
        assert_eq!(resolve(&sub, &["../base.txt"]).unwrap(), ["../base.txt"]);
        assert_eq!(resolve(&dir, &["s/a.txt"]).unwrap(), ["s/a.txt"]);

        // 루트 기준 이름 거부
        for name in ["base.txt", "s/a.txt", "./base.txt"] {
            let error = resolve(&sub, &[name]).unwrap_err();
            assert!(
                error.contains(name) && error.contains("requested folder s"),
                "{error}"
            );
        }

        // 디스크에서 지운 파일
        std::fs::remove_file(sub.join("both.txt")).unwrap();
        assert_eq!(resolve(&sub, &["both.txt"]).unwrap(), ["both.txt"]);
        std::fs::remove_file(dir.join("base.txt")).unwrap();
        assert!(resolve(&sub, &["base.txt"]).is_err());

        // 어디에도 없는 이름은 git이 판정
        assert_eq!(resolve(&sub, &["none.txt"]).unwrap(), ["none.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_waiting_change_ends_with_its_cancelled_call() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-scope-turn");
        let args = json!({ "path": dir.display().to_string() });
        let first = open_scope(&args).unwrap();
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
                let _scope = crate::core::cancel::enter_cancel_scope(Some(flag));
                let error = open_scope(&args).err().unwrap();
                assert!(error.contains("was cancelled"), "{error}");
                // 읽기는 순번 없음
                assert!(open_read_scope(&args).is_ok());
            });
        });
        drop(first);
        assert!(open_scope(&args).unwrap()._turn.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_change_past_the_wait_limit_is_refused() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-scope-limit");
        let args = json!({ "path": dir.display().to_string() });
        let first = open_scope(&args).unwrap();
        let limit = Duration::from_millis(120);
        let started = Instant::now();
        let refused = ChangeTurn::take(&first.worktree, limit).err().unwrap();
        assert!(started.elapsed() >= limit);
        assert!(
            refused.contains("still running") && refused.contains("Nothing was changed"),
            "{refused}"
        );

        // 거절된 호출은 앞선 순번을 남김
        assert!(ChangeTurn::take(&first.worktree, limit).is_err());
        drop(first);
        assert!(open_scope(&args).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn existing_or_tracked_names_with_brackets_stay_literal() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-scope-literal");
        std::fs::write(dir.join("[id].txt"), "x").unwrap();
        assert_eq!(
            resolve(&dir, &["[id].txt"]).unwrap(),
            [":(literal)[id].txt"]
        );
        run_git(&dir, &git_args(&["add", "."])).unwrap();
        std::fs::remove_file(dir.join("[id].txt")).unwrap();
        assert_eq!(
            resolve(&dir, &["[id].txt"]).unwrap(),
            [":(literal)[id].txt"]
        );
        assert_eq!(resolve(&dir, &["[ab]*.txt"]).unwrap(), ["[ab]*.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

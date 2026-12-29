//! commit.rs
//! tools::git::commit
//!
//! commit-git-staged and amend-git-commit handlers with Conventional Commit checks and identity resolution.
//! filesToStage commits through `commit --only` so already staged entries stay staged.
//! A refused, failed, or cancelled commit leaves the index as it was, and a commit that exists is reported even when git did not finish.
//! Git writes the index only after the branch moved and its hooks ran, so a run cut in between is completed here.
//! A plain commit is one git run: the index and HEAD are read from their files, and the identity is asked for only after git refused to commit without one.
//! Where git may know the author but not the committer it refuses only after the pre-commit hook, so the identity is asked for first.
//!

use super::repo::{GIT_TIMEOUT_MS, checked_stdout, git_args, run_git, string_array};
use super::scope::{
    GitScope, NAMES_ON_ARGV_MAX, TempFile, failure_text, names_length, open_scope, split_for_argv,
};
use super::snapshot::{read_head, read_index, read_landed};
use crate::core::args_ref::read_text_slice;
use crate::core::cancel::enter_cancel_scope;
use crate::core::config::{describe_nearby, ensure_path_allowed, home_dir};
use crate::core::external::{ExternalTool, run_external};
use crate::core::process::tree::{ChangeKind, GitFolders};
use crate::core::response::RawResult;
use crate::tools::args::common::bool_field;
use serde_json::{Value, json};
use std::cell::LazyCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// 이름을 모두 적는 안내의 길이 한도
const SHOWN_NAMES_MAX: usize = 1_000;
// 남이 인덱스를 잠근 동안의 복구 재시도
const REPAIR_TRIES: usize = 5;
const REPAIR_PAUSE: Duration = Duration::from_millis(50);
// 커밋이 끝내는 상태 표시와 그 해제 명령
const ENDED_STATES: [(&str, &[&str]); 3] = [
    ("MERGE_HEAD", &["merge", "--quit"]),
    (
        "CHERRY_PICK_HEAD",
        &["update-ref", "-d", "CHERRY_PICK_HEAD"],
    ),
    ("REVERT_HEAD", &["update-ref", "-d", "REVERT_HEAD"]),
];

// 1. Commit tools -------------------------------------------------------------
pub fn handle_commit_git_staged(args: &Value) -> RawResult {
    let scope = match open_scope(args) {
        Ok(scope) => scope,
        Err(error) => return RawResult::error(error),
    };

    let message = match commit_message(args) {
        Ok(message) => message,
        Err(error) => return RawResult::error(error),
    };
    if !looks_conventional(&message) {
        return RawResult::error(
            "Commit message must start with a Conventional Commit header like 'fix: summary'",
        );
    }
    let files = string_array(args, "filesToStage").unwrap_or_default();
    let specs = match scope.resolve_names(&files, &[]) {
        Ok(specs) => specs,
        Err(error) => return RawResult::error(error),
    };
    let author = author_identity(args);
    let mut command = vec!["commit".to_string()];
    if !files.is_empty() {
        command.push("--only".to_string());
    }
    if let Some((name, email)) = &author {
        command.push("--author".to_string());
        command.push(format!("{name} <{email}>"));
    }
    let amend = bool_field(args, "amend", false);
    if amend {
        command.push("--amend".to_string());
        // --amend 는 author date 를 원래 커밋 시각으로 보존하므로 amend 시각으로 갱신한다.
        command.push("--date=now".to_string());
    }
    if bool_field(args, "allowEmpty", false) {
        command.push("--allow-empty".to_string());
    }
    if bool_field(args, "noVerify", false) {
        command.push("--no-verify".to_string());
    }
    let landed = match run_commit(
        &scope,
        author.as_ref(),
        command,
        Some(&message),
        &specs,
        amend,
    ) {
        Ok(landed) => landed,
        Err(error) => return RawResult::error(error),
    };

    // The caller already holds the commit message; echoing it back only doubles tokens.
    let oid = landed.oid;
    RawResult::structured(
        format!("[{oid}] {}{}", first_line(&message), landed.note),
        json!({
            "path": scope.worktree.display().to_string(),
            "oid": oid
        }),
    )
}
// Amend the existing HEAD commit. A new message replaces the header; otherwise --no-edit reuses it.
pub fn handle_amend_git_commit(args: &Value) -> RawResult {
    let scope = match open_scope(args) {
        Ok(scope) => scope,
        Err(error) => return RawResult::error(error),
    };

    // Amend rewrites HEAD, so a commit must already exist; report it clearly instead of git's raw error.
    // filesToStage 가 있으면 intent-to-add 가 빈 저장소에 상태를 남기므로 먼저 확인한다. 없으면
    // 실패 응답 직전에만 확인해 기존 우선순위 (커밋 없음 > 인자 오류 > git 오류)를 그대로 지킨다.
    let no_commits = "Cannot amend: repository has no commits yet";
    let files = string_array(args, "filesToStage").unwrap_or_default();
    let head_missing = || {
        let is_recorded = scope.is_plain && read_head(&scope.worktree).is_some();
        let probe = git_args(&["rev-parse", "--verify", "HEAD"]);
        !is_recorded && run_git(&scope.worktree, &probe).is_err()
    };
    if !files.is_empty() && head_missing() {
        return RawResult::error(no_commits);
    }
    let fail = |error: String| {
        if files.is_empty() && head_missing() {
            return RawResult::error(no_commits);
        }
        RawResult::error(error)
    };
    // --author and --reset-author both rewrite authorship; combining them is ambiguous.
    let author = author_identity(args);
    let reset_author = bool_field(args, "resetAuthor", false);
    if author.is_some() && reset_author {
        return fail("author and resetAuthor cannot be combined".to_string());
    }
    let new_message = match optional_commit_message(args) {
        Ok(message) => message,
        Err(error) => return fail(error),
    };
    if let Some(message) = &new_message
        && !looks_conventional(message)
    {
        return fail(
            "Commit message must start with a Conventional Commit header like 'fix: summary'"
                .to_string(),
        );
    }
    let specs = match scope.resolve_names(&files, &[]) {
        Ok(specs) => specs,
        Err(error) => return fail(error),
    };
    let mut command = git_args(&["commit", "--amend"]);
    // --amend 는 author date 를 원래 커밋 시각으로 보존하므로 --date=now 로
    // 커밋 시간을 amend 시각으로 갱신한다(committer date 는 항상 현재).
    command.push("--date=now".to_string());
    if !files.is_empty() {
        command.push("--only".to_string());
    }
    if let Some((name, email)) = &author {
        command.push("--author".to_string());
        command.push(format!("{name} <{email}>"));
    }
    if reset_author {
        command.push("--reset-author".to_string());
    }
    if new_message.is_none() {
        command.push("--no-edit".to_string());
    }
    if bool_field(args, "allowEmpty", false) {
        command.push("--allow-empty".to_string());
    }
    if bool_field(args, "noVerify", false) {
        command.push("--no-verify".to_string());
    }
    let landed = match run_commit(
        &scope,
        author.as_ref(),
        command,
        new_message.as_deref(),
        &specs,
        true,
    ) {
        Ok(landed) => landed,
        Err(error) => return fail(error),
    };
    // --no-edit keeps the old header, so the echo line then uses the subject read back from HEAD.
    let subject = match &new_message {
        Some(message) => first_line(message),
        None => &landed.subject,
    };
    let oid = &landed.oid;

    RawResult::structured(
        format!("[{oid}] {subject}{}", landed.note),
        json!({
            "path": scope.worktree.display().to_string(),
            "oid": oid
        }),
    )
}
// 2. Commit run ---------------------------------------------------------------
struct LandedCommit {
    oid: String,
    subject: String,
    // git이 끝나지 못한 커밋의 안내
    note: String,
}
// filesToStage 는 commit --only pathspec 으로 지정 파일만 커밋 (기존 staged 항목 유지)
fn run_commit(
    scope: &GitScope,
    author: Option<&(String, String)>,
    mut command: Vec<String>,
    message: Option<&str>,
    specs: &[String],
    amend: bool,
) -> Result<LandedCommit, String> {
    // 1. 커밋 신원 (작성자만 아는 커밋과 amend 는 훅 뒤에야 거절되므로 먼저 조회)
    let is_known = author.is_some() || amend || has_own_author(&scope.worktree);
    let identity = if is_known {
        identity_flags(&scope.worktree, author)?
    } else {
        git_args(&["-c", "user.useConfigOnly=true"])
    };

    // 2. 메시지 (명령행 한도를 넘는 글은 파일로)
    let mut message_file = None;
    if let Some(message) = message {
        let mut text = message.to_string();
        if names_length(std::slice::from_ref(&text)) > NAMES_ON_ARGV_MAX / 2 {
            // -m 처럼 끝 줄 완성
            if !text.ends_with('\n') {
                text.push('\n');
            }
            let file = TempFile::create(&text)
                .map_err(|error| format!("Failed to write the message for git: {error}"))?;
            command.push(format!("--file={}", file.0.display()));
            message_file = Some(file);
        } else {
            command.extend(["-m".to_string(), text]);
        }
    }

    // 3. untracked 파일 추적 시작
    let (added, old_index) = track_new_files(scope, specs)?;

    // 4. 커밋 실행
    let started = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let old_log = head_log_size(&scope.worktree);
    let old_states = state_marks(&scope.worktree);
    let kind = if specs.is_empty() {
        ChangeKind::Commit
    } else {
        ChangeKind::CommitPaths
    };
    let run =
        |identity: &[String]| scope.run_on_names([identity, &command].concat(), specs, Some(kind));
    // git이 커밋 뒤 인덱스 쓰기에 실패한 문구
    let is_updated = |error: &str| {
        error.contains("repository has been updated")
            || error.contains("aborted by the reference-transaction hook")
    };
    let mut output = run(&identity);
    // 설정에 신원이 없으면 git 은 훅보다 먼저 거절
    let is_refused = output.as_ref().is_ok_and(|output| {
        output.status_code == Some(128) && !output.stdout_capped && !is_updated(&output.stderr)
    });
    if !is_known
        && is_refused
        && old_log == head_log_size(&scope.worktree)
        && let Ok(fallback) = identity_flags(&scope.worktree, None)
        && !fallback.is_empty()
    {
        output = run(&fallback);
    }
    drop(message_file);
    // 취소된 호출도 결과 확인과 되돌리기는 완료
    let _cleanup = enter_cancel_scope(None);
    let (error, is_cut_short) = match &output {
        Ok(output) => match failure_text(output) {
            Some(error) => {
                let is_landed = output.stdout_capped || is_updated(&error);
                (error, is_landed)
            }
            None => {
                let landed = scope
                    .is_plain
                    .then(|| read_landed(&scope.worktree, &output.stdout));
                let (oid, subject) = landed
                    .flatten()
                    .unwrap_or_else(|| head_oid_subject(&scope.worktree));
                return Ok(LandedCommit {
                    oid,
                    subject,
                    note: String::new(),
                });
            }
        },
        Err(error) => {
            let is_stopped = error.contains("timed out") || error.contains("was cancelled");
            (error.clone(), is_stopped)
        }
    };

    // 5. 중단 전 만들어진 커밋
    let is_logged = old_log.is_none() || old_log != head_log_size(&scope.worktree);
    if is_cut_short && is_logged && head_commit_is_new(&scope.worktree, started, amend) {
        let finish = finish_commit(scope, specs, old_index.as_deref(), &old_states);
        let (oid, subject) = head_oid_subject(&scope.worktree);
        return Ok(LandedCommit {
            oid,
            subject,
            note: format!("\nThe commit exists, but git did not finish after it: {error}{finish}"),
        });
    }

    // 6. 추적 시작 되돌리기
    match untrack_files(scope, &added) {
        Ok(()) => Err(error),
        Err(left) => Err(format!("{error}\n{left}")),
    }
}
// Take the steps git had left after the commit: index entries of the committed names, then the end of a merge, cherry-pick, or revert.
// Hooks stay off, since one of them may be what blocked git.
fn finish_commit(
    scope: &GitScope,
    specs: &[String],
    old_index: Option<&str>,
    old_states: &[Option<Vec<u8>>; ENDED_STATES.len()],
) -> String {
    let no_hooks = ["-c", "core.hooksPath=/dev/null"];
    let mut note = String::new();

    // 1. 커밋된 이름의 인덱스 항목
    if !specs.is_empty() {
        let mut updated = update_index_entries(scope, specs, old_index, &no_hooks);
        for _ in 1..REPAIR_TRIES {
            if !matches!(&updated, Err(error) if error.contains("index.lock")) {
                break;
            }
            std::thread::sleep(REPAIR_PAUSE);
            updated = update_index_entries(scope, specs, old_index, &no_hooks);
        }
        let names = Some(specs.join("\" \""))
            .filter(|names| names.len() <= SHOWN_NAMES_MAX)
            .map_or("<the filesToStage names>".to_string(), |names| {
                format!("\"{names}\"")
            });
        note.push_str(&match updated {
            Ok(false) => String::new(),
            Ok(true) => "\nThe index was then updated to match the commit.".to_string(),
            Err(error) => format!(
                "\nThe index is still behind the commit, so the next commit would undo it. Run this first: git -C \"{}\" reset -- {names} ({error})",
                scope.folder.display()
            ),
        });
    }

    // 2. 커밋 전부터 그대로 남은 병합, 체리픽, 되돌리기 표시
    let states = state_marks(&scope.worktree);
    let has_autostash = GitFolders::locate(&scope.worktree)
        .git_dir
        .join("MERGE_AUTOSTASH")
        .exists();
    for (index, (marker, command)) in ENDED_STATES.iter().enumerate() {
        if states[index].is_none() || states[index] != old_states[index] {
            continue;
        }
        let quit = git_args(&[&no_hooks[..], command].concat());
        if let Err(error) = run_git(&scope.worktree, &quit) {
            note.push_str(&format!(
                "\n{marker} is still set although the commit ended it. Run this first: git -C \"{}\" {} ({error})",
                scope.worktree.display(),
                command.join(" ")
            ));
        } else if has_autostash && *marker == "MERGE_HEAD" {
            note.push_str(&format!(
                "\nThe uncommitted work that the merge had set aside (autostash) is now in the stash list. To bring it back: git -C \"{}\" stash pop",
                scope.worktree.display()
            ));
        }
    }
    note
}
// Write the entries an uncut commit would leave for the names that still have their entry from before it; true when there was one.
// A name staged anew since then stays as it is.
fn update_index_entries(
    scope: &GitScope,
    specs: &[String],
    old_index: Option<&str>,
    no_hooks: &[&str],
) -> Result<bool, String> {
    // 0. 너무 커서 비교할 항목이 없는 인덱스는 이름 전체
    let reset = git_args(&[no_hooks, &["reset", "--quiet"]].concat());
    let Some(old_index) = old_index else {
        let output = scope.run_on_names(reset, specs, Some(ChangeKind::Index))?;
        return failure_text(&output).map_or(Ok(true), Err);
    };

    // 1. HEAD 와 다른 이름, 이어서 지금의 항목
    let compare = [
        "diff-index",
        "--cached",
        "--raw",
        "-z",
        "--no-abbrev",
        "--no-renames",
        "--no-relative",
        "--ita-invisible-in-index",
        "--ignore-submodules=none",
        "HEAD",
    ];
    let changes = scope.read_on_names(&compare, specs)?;
    let listing = scope.read_on_names(&["ls-files", "-s", "-z", "--full-name"], specs)?;
    let current = index_entries(&listing);
    let old = index_entries(old_index);

    // 2. 커밋 전 항목 그대로인 이름
    let keeps_mode = LazyCell::new(|| {
        let probe = git_args(&["config", "--type=bool", "--get", "core.fileMode"]);
        run_git(&scope.worktree, &probe).is_ok_and(|value| value.trim() == "false")
    });
    let mut behind = BTreeSet::new();
    let mut with_mode = BTreeSet::new();
    let mut fields = changes.split_terminator('\0');
    while let (Some(change), Some(name)) = (fields.next(), fields.next()) {
        let parts: Vec<&str> = change.trim_start_matches(':').split(' ').collect();
        let [head_mode, _, head_oid, _, status] = parts[..] else {
            return Err(format!("unexpected git diff-index output: {change}"));
        };
        let entry = current.get(name);
        let mut entry_parts = entry
            .and_then(|stages| stages.first())
            .map_or("", |stage| stage)
            .split(' ');
        let mode = entry_parts.next().unwrap_or_default();
        let oid = entry_parts.next().unwrap_or_default();
        // 추적만 시작한 항목 (빈 파일의 reset 은 이 표시를 남김)
        let is_intent = status == "D" && entry.is_some();
        if entry != old.get(name) && (!is_intent || old.contains_key(name)) {
            continue;
        }
        if is_intent {
            with_mode.insert(format!("{head_mode},{head_oid},{name}"));
            continue;
        }
        // 실행 권한을 파일에서 읽지 않는 저장소는 커밋도 인덱스의 권한을 유지
        let is_mode_kept = entry.is_some_and(|stages| stages.len() == 1)
            && mode != head_mode
            && mode.starts_with("100")
            && head_mode.starts_with("100")
            && *keeps_mode;
        if !is_mode_kept {
            behind.insert(format!(":(top,literal){name}"));
        } else if oid != head_oid {
            with_mode.insert(format!("{mode},{head_oid},{name}"));
        }
    }

    // 3. 항목 쓰기
    let behind = Vec::from_iter(behind);
    let with_mode = Vec::from_iter(with_mode);
    if !behind.is_empty() {
        let output = scope.run_on_names(reset, &behind, Some(ChangeKind::Index))?;
        failure_text(&output).map_or(Ok(()), Err)?;
    }
    for group in split_for_argv(&with_mode, NAMES_ON_ARGV_MAX / 2) {
        let mut command = git_args(&[no_hooks, &["update-index"]].concat());
        for entry in group {
            command.extend(["--cacheinfo".to_string(), entry.clone()]);
        }
        let output = scope.run_on_names(command, &[], Some(ChangeKind::Index))?;
        failure_text(&output).map_or(Ok(()), Err)?;
    }
    Ok(!behind.is_empty() || !with_mode.is_empty())
}
// ls-files -s -z 의 이름별 항목 (충돌한 이름은 단계마다 하나, 나눈 묶음에 겹쳐 나온 이름은 한 번)
fn index_entries(listing: &str) -> BTreeMap<&str, Vec<&str>> {
    let mut entries: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (entry, name) in listing
        .split_terminator('\0')
        .filter_map(|line| line.split_once('\t'))
    {
        let stages = entries.entry(name).or_default();
        if !stages.contains(&entry) {
            stages.push(entry);
        }
    }
    entries
}
// Mark the untracked files among the pathspecs intent-to-add, which `commit --only` needs.
// Returns their names and the index entries from before (None when they are too many to read).
fn track_new_files(
    scope: &GitScope,
    specs: &[String],
) -> Result<(Vec<String>, Option<String>), String> {
    if specs.is_empty() {
        return Ok((Vec::new(), None));
    }

    // 1. 인덱스에 없는 이름만 (없는 파일은 commit이 판정)
    let snapshot = scope.is_plain.then(|| read_index(&scope.worktree));
    let (listing, is_whole) = if let Some(listing) = snapshot.flatten() {
        (listing, true)
    } else {
        let command = git_args(&["ls-files", "-s", "-z"]);
        let output = run_external(
            ExternalTool::Git,
            &command,
            Some(&scope.worktree),
            Some(GIT_TIMEOUT_MS),
        )?;
        // 출력 상한을 넘는 인덱스는 이름만
        if output.stdout_capped {
            let names = git_args(&["ls-files", "-z"]);
            (run_git(&scope.worktree, &names)?, false)
        } else {
            (checked_stdout(output)?, true)
        }
    };
    // 끝 NUL 뒤의 빈 이름은 저장소 루트와 겹친다
    let tracked: BTreeSet<&str> = listing
        .split_terminator('\0')
        .map(|line| {
            line.split_once('\t')
                .filter(|_| is_whole)
                .map_or(line, |(_, name)| name)
        })
        .collect();
    let pending: Vec<String> = specs
        .iter()
        .filter(|spec| {
            let literal = spec.strip_prefix(":(literal)");
            let name = literal.unwrap_or(spec);
            let is_tracked = scope
                .root_name(name)
                .is_some_and(|name| tracked.contains(name.as_str()));
            let is_pattern =
                literal.is_none() && (spec.starts_with(':') || spec.contains(['*', '?', '[']));
            !is_tracked && (is_pattern || scope.folder.join(name).symlink_metadata().is_ok())
        })
        .cloned()
        .collect();
    if pending.is_empty() {
        return Ok((Vec::new(), is_whole.then_some(listing)));
    }

    // 2. 추적 시작 (삭제는 staged 하지 않음)
    let command = git_args(&["add", "--verbose", "--intent-to-add", "--ignore-removal"]);
    let output = match scope.run_on_names(command, &pending, Some(ChangeKind::Index)) {
        Ok(output) => output,
        Err(error) => {
            // 중단된 추적 시작 되돌리기
            let _cleanup = enter_cancel_scope(None);
            let listed = scope.read_on_names(&["ls-files", "-z", "--full-name"], &pending)?;
            let added: Vec<String> = listed
                .split_terminator('\0')
                .filter(|name| !tracked.contains(name))
                .map(str::to_string)
                .collect();
            return match untrack_files(scope, &added) {
                Ok(()) => Err(error),
                Err(left) => Err(format!("{error}\n{left}")),
            };
        }
    };
    let added: Vec<String> = output
        .stdout
        .lines()
        .filter_map(|line| line.strip_prefix("add '")?.strip_suffix('\''))
        .filter(|name| !tracked.contains(name))
        .map(str::to_string)
        .collect();
    let Some(error) = failure_text(&output) else {
        return Ok((added, is_whole.then_some(listing)));
    };
    match untrack_files(scope, &added) {
        Ok(()) => Err(error),
        Err(left) => Err(format!("{error}\n{left}")),
    }
}
// Drop the entries this call marked intent-to-add; entries staged with content since then stay.
fn untrack_files(scope: &GitScope, added: &[String]) -> Result<(), String> {
    if added.is_empty() {
        return Ok(());
    }
    // 이름 변경 판정은 추적만 시작한 새 이름을 A 목록에서 뺀다
    let intents = git_args(&[
        "diff",
        "--name-only",
        "--no-renames",
        "-z",
        "--diff-filter=A",
        "--",
    ]);
    let dropped = run_git(&scope.worktree, &intents).and_then(|listing| {
        let intents: BTreeSet<&str> = listing.split_terminator('\0').collect();
        let specs: Vec<String> = added
            .iter()
            .filter(|name| intents.contains(name.as_str()))
            .map(|name| format!(":(top,literal){name}"))
            .collect();
        if specs.is_empty() {
            return Ok(());
        }
        let command = git_args(&["rm", "--cached", "--quiet", "--force"]);
        let output = scope.run_on_names(command, &specs, Some(ChangeKind::Index))?;
        failure_text(&output).map_or(Ok(()), Err)
    });
    dropped.map_err(|error| {
        format!(
            "Files left marked intent-to-add: {} ({error})",
            added.join(", ")
        )
    })
}
// HEAD 기록 파일 크기 (같은 초에 만들어진 이전 커밋 구분, 파일이 없으면 시각만으로 판정)
fn head_log_size(worktree: &Path) -> Option<u64> {
    let log = GitFolders::locate(worktree).git_dir.join("logs/HEAD");
    log.metadata().ok().map(|meta| meta.len())
}
fn state_marks(worktree: &Path) -> [Option<Vec<u8>>; ENDED_STATES.len()] {
    let git_dir = GitFolders::locate(worktree).git_dir;
    ENDED_STATES.map(|(marker, _)| std::fs::read(git_dir.join(marker)).ok())
}
// 시작 시각 이후 이 저장소의 HEAD에 기록된 같은 종류의 커밋
fn head_commit_is_new(worktree: &Path, started: u64, amend: bool) -> bool {
    let probe = git_args(&[
        "log",
        "-g",
        "-1",
        "--no-show-signature",
        "--date=unix",
        "--format=%gd%n%gs",
        "HEAD",
    ]);
    let Ok(entry) = run_git(worktree, &probe) else {
        return false;
    };
    let mut lines = entry.lines();
    let recorded = lines
        .next()
        .and_then(|selector| selector.split_once('{')?.1.strip_suffix('}'))
        .and_then(|time| time.parse::<u64>().ok());
    let action = lines.next().unwrap_or_default();
    recorded.is_some_and(|time| time >= started)
        && action.starts_with("commit")
        && action.starts_with("commit (amend)") == amend
}
// 3. Message and identity helpers ---------------------------------------------
fn commit_message(args: &Value) -> Result<String, String> {
    if let Some(path) = args.get("messagePath").and_then(Value::as_str) {
        let path = ensure_path_allowed(path)?;
        let offset = args
            .get("messageOffset")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize;
        let length = args
            .get("messageLength")
            .and_then(Value::as_u64)
            .map(|value| value as usize);
        let mut text = read_text_slice(&path, offset, length).map_err(|error| {
            if path.exists() {
                return error;
            }
            format!(
                "Path does not exist: {}{}",
                path.display(),
                describe_nearby(&path)
            )
        })?;
        // 저장용 BOM 은 메시지가 아님
        if offset == 0 && text.starts_with('\u{FEFF}') {
            text.drain(..'\u{FEFF}'.len_utf8());
        }
        return Ok(text);
    }
    args.get("message")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "message or messagePath is required".to_string())
}
// Like commit_message but yields None when neither message nor messagePath is given,
// so amend can fall back to --no-edit and keep HEAD's existing message.
fn optional_commit_message(args: &Value) -> Result<Option<String>, String> {
    if args.get("message").and_then(Value::as_str).is_some()
        || args.get("messagePath").and_then(Value::as_str).is_some()
    {
        return commit_message(args).map(Some);
    }
    Ok(None)
}
// author 객체가 있으면 (name, email) 쌍을, 없으면 None(git config 신원 사용)을 반환.
fn author_identity(args: &Value) -> Option<(String, String)> {
    let author = args.get("author").and_then(Value::as_object)?;
    let name = author
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("rust-fs-mcp");
    let email = author
        .get("email")
        .and_then(Value::as_str)
        .unwrap_or("rust-fs-mcp@example.invalid");
    Some((name.to_string(), email.to_string()))
}
// 신원 우선순위: author 인자(커밋터 겸용) > git config > rust-fs-mcp 폴백.
// -c 는 local config 보다 우선하므로 폴백은 config 에 없는 항목에만 주입한다.
fn identity_flags(
    worktree: &Path,
    author: Option<&(String, String)>,
) -> Result<Vec<String>, String> {
    if let Some((name, email)) = author {
        return Ok(vec![
            "-c".to_string(),
            format!("user.name={name}"),
            "-c".to_string(),
            format!("user.email={email}"),
        ]);
    }
    let (name, email) = config_identity(worktree)?;
    let mut flags = Vec::new();
    if name.is_none() {
        flags.push("-c".to_string());
        flags.push("user.name=rust-fs-mcp".to_string());
    }
    if email.is_none() {
        flags.push("-c".to_string());
        flags.push("user.email=rust-fs-mcp@example.invalid".to_string());
    }
    Ok(flags)
}
// user 설정 없이도 작성자가 정해질 수 있는 커밋 (넓게 답해도 신원 조회 한 번만 추가)
fn has_own_author(worktree: &Path) -> bool {
    // 1. 환경 변수와 진행 중인 체리픽 (reftable 은 그 표시를 파일로 두지 않음)
    let folders = GitFolders::locate(worktree);
    if ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL"]
        .iter()
        .any(|name| std::env::var_os(name).is_some())
        || folders.git_dir.join("CHERRY_PICK_HEAD").exists()
        || folders.common_dir.join("reftable").is_dir()
    {
        return true;
    }

    // 2. author, committer, include 를 적은 저장소와 사용자 설정
    let mut files = vec![
        folders.common_dir.join("config"),
        folders.git_dir.join("config.worktree"),
    ];
    if let Some(global) = std::env::var_os("GIT_CONFIG_GLOBAL") {
        files.push(global.into());
    } else {
        let homes = [std::env::var_os("HOME").map(PathBuf::from), home_dir()];
        for home in homes.into_iter().flatten() {
            files.extend([home.join(".gitconfig"), home.join(".config/git/config")]);
        }
        let shared = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
        files.extend(shared.map(|folder| folder.join("git/config")));
    }
    files.iter().any(|file| {
        let config = std::fs::read(file).unwrap_or_default();
        String::from_utf8_lossy(&config).lines().any(|line| {
            let line = line.trim_start().to_ascii_lowercase();
            ["[author", "[committer", "[include"]
                .iter()
                .any(|section| line.starts_with(section))
        })
    })
}
// HEAD의 oid와 subject를 git show 1회로 함께 읽는다(커밋/어멘드 후 프로브 스폰 절감, 서명 검증 글 제외).
fn head_oid_subject(worktree: &Path) -> (String, String) {
    let args = git_args(&[
        "show",
        "-s",
        "--no-show-signature",
        "--format=%H%n%s",
        "HEAD",
    ]);
    // 커밋은 이미 끝났으므로 일시 실패는 한 번 더 조회
    let Ok(output) = run_git(worktree, &args).or_else(|_| run_git(worktree, &args)) else {
        return (String::new(), String::new());
    };
    let mut lines = output.lines();
    let oid = lines.next().unwrap_or("").trim().to_string();
    let subject = lines.next().unwrap_or("").trim().to_string();
    (oid, subject)
}
// user.name/user.email 을 git config 1회 호출로 읽는다(system>global>local 순 출력, 마지막 값 우선).
// 캐시 금지: 낡은 신원이 폴백으로 커밋될 위험
fn config_identity(worktree: &Path) -> Result<(Option<String>, Option<String>), String> {
    let probe = git_args(&["config", "--get-regexp", "^user\\."]);
    let output = run_external(
        ExternalTool::Git,
        &probe,
        Some(worktree),
        Some(GIT_TIMEOUT_MS),
    )?;
    // 종료 코드 1은 항목 없음, 그 밖의 실패는 폴백 신원으로 넘기지 않음
    if output.status_code == Some(1) {
        return Ok((None, None));
    }
    let output = checked_stdout(output)?;
    let mut name = None;
    let mut email = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("user.name ") {
            name = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("user.email ") {
            email = Some(value.trim().to_string());
        }
    }
    Ok((name, email))
}
fn looks_conventional(message: &str) -> bool {
    let Some(header) = message.lines().next() else {
        return false;
    };
    let Some((kind, summary)) = header.split_once(": ") else {
        return false;
    };

    // 1. 파괴적 변경 표시와 범위 (범위는 언어 무관)
    let kind = kind.strip_suffix('!').unwrap_or(kind);
    let (kind, scope) = match kind.strip_suffix(')').map(|kind| kind.split_once('(')) {
        Some(Some((kind, scope))) => (kind, Some(scope)),
        Some(None) => return false,
        None => (kind, None),
    };
    let valid_scope =
        scope.is_none_or(|scope| !scope.trim().is_empty() && !scope.contains(['(', ')']));

    // 2. 소문자 영문 타입, 요약은 언어 무관
    let valid_type = kind.starts_with(|first: char| first.is_ascii_lowercase())
        && kind
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    valid_type && valid_scope && summary.chars().any(char::is_alphanumeric)
}
fn first_line(value: &str) -> &str {
    value.lines().next().unwrap_or("")
}
#[cfg(test)]
mod tests {
    use super::super::handle_show_git_revision;
    use super::super::repo::temp_repo;
    use super::super::scope::temp_repo_with_subfolder;
    use super::*;

    fn committed_names(dir: &Path) -> Vec<String> {
        run_git(
            dir,
            &git_args(&["show", "--name-only", "--format=", "HEAD"]),
        )
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
    }
    fn write_hook(dir: &Path, name: &str, script: &str) {
        let hook = dir.join(".git/hooks").join(name);
        std::fs::create_dir_all(dir.join(".git/hooks")).unwrap();
        std::fs::write(&hook, format!("#!/bin/sh\n{script}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }
    // 전역 설정을 `.git/global` 로 바꾼 프로세스의 시험 (없으면 빈 설정)
    fn run_child_test(dir: &Path, name: &str, envs: &[(&str, &str)]) {
        let global = dir.join(".git/global");
        let mut options = std::fs::File::options();
        options.create(true).append(true).open(&global).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("tools::git::commit::tests::{name}"),
                "--ignored",
                "--nocapture",
            ])
            .env("RFM_GIT_CHILD_PATH", dir)
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(envs.iter().copied())
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{envs:?}\n{stdout}\n{stderr}"
        );
    }
    #[test]
    fn conventional_header_detected() {
        assert!(looks_conventional("feat: add thing"));
        assert!(looks_conventional("fix(core): correct path"));
        assert!(looks_conventional("fix: 섹타 단말기 매입취소 기본값 차단"));
        for header in [
            "feat!: x",
            "fix(web2): x",
            "feat(API): x",
            "fix(a/b): x",
            "feat(한글): x",
            "feat(api)!: drop v1",
            "i18n: x",
            "chore: 1.2.3",
        ] {
            assert!(looks_conventional(header), "{header}");
        }
        for header in [
            "no type here",
            "WIP",
            "WIP: x",
            "Feat: x",
            ": x",
            "(core): x",
            "fix(): x",
            "fix(core: x",
            "fix core): x",
            "fix(a)(b): x",
            "fix!(core): x",
            "fix:x",
            "fix: ",
        ] {
            assert!(!looks_conventional(header), "{header}");
        }
    }
    #[test]
    fn author_identity_formats_name_and_email() {
        let args = json!({ "author": { "name": "Jane", "email": "jane@example.com" } });
        assert_eq!(
            author_identity(&args),
            Some(("Jane".to_string(), "jane@example.com".to_string()))
        );
        assert_eq!(author_identity(&json!({})), None);
    }
    #[test]
    fn commit_identity_prefers_config_then_author_arg() {
        // author 인자 없이 커밋하면 local git config 신원이 author/committer 모두에
        // 기록되어야 한다(rust-fs-mcp 강제 주입 회귀 방지).
        let dir = temp_repo("rust-fs-mcp-ident");
        run_git(&dir, &git_args(&["config", "user.name", "Matrix Tester"])).unwrap();
        run_git(
            &dir,
            &git_args(&["config", "user.email", "matrix@example.com"]),
        )
        .unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: config identity",
            "filesToStage": [dir.join("a.txt").display().to_string()]
        }));
        assert!(!commit.is_error, "{commit:?}");
        let line = run_git(
            &dir,
            &git_args(&["show", "-s", "--format=%an|%cn|%ae|%ce", "HEAD"]),
        )
        .unwrap();
        assert_eq!(
            line.trim(),
            "Matrix Tester|Matrix Tester|matrix@example.com|matrix@example.com"
        );

        // author 인자를 주면 author 와 committer 가 모두 그 신원이 된다.
        std::fs::write(dir.join("a.txt"), "y").unwrap();
        let authored = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: author arg identity",
            "filesToStage": [dir.join("a.txt").display().to_string()],
            "author": { "name": "Jane", "email": "jane@example.com" }
        }));
        assert!(!authored.is_error, "{authored:?}");
        let line = run_git(&dir, &git_args(&["show", "-s", "--format=%an|%cn", "HEAD"])).unwrap();
        assert_eq!(line.trim(), "Jane|Jane");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_commit_starts_git_once_and_fills_in_a_missing_identity() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-starts");
        let trace = dir.join(".git/trace").display().to_string();
        run_child_test(
            &dir,
            "commit_starts_child_run",
            &[("GIT_TRACE2_EVENT", &trace)],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    #[ignore = "child process of a_commit_starts_git_once_and_fills_in_a_missing_identity"]
    fn commit_starts_child_run() {
        let dir = std::path::PathBuf::from(std::env::var_os("RFM_GIT_CHILD_PATH").unwrap());
        let path = dir.display().to_string();
        write_hook(&dir, "pre-commit", "echo ran >> .git/hook-runs");
        // git 이 스스로 띄운 자식은 부모 id 뒤에 `/` 로 이어진다
        let starts = || {
            let trace = std::fs::read_to_string(dir.join(".git/trace")).unwrap_or_default();
            let events = trace
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap());
            events
                .filter(|event| event["event"] == "start")
                .filter(|event| !event["sid"].as_str().unwrap().contains('/'))
                .count()
        };
        let mut turn = 0;
        let mut assert_starts = |file: Option<&str>, amend: bool, expected: usize| {
            turn += 1;
            let mut args = json!({ "path": path, "message": "test: starts", "allowEmpty": true });
            if let Some(file) = file {
                std::fs::write(dir.join(file), format!("{turn}\n")).unwrap();
                args["filesToStage"] = json!([file]);
            }
            let handler = if amend {
                handle_amend_git_commit
            } else {
                handle_commit_git_staged
            };
            let before = starts();
            let landed = handler(&args);
            assert!(!landed.is_error, "{landed:?}");
            assert_eq!(starts() - before, expected, "{file:?} {amend}");
            let hooks = std::fs::read_to_string(dir.join(".git/hook-runs")).unwrap();
            assert_eq!(hooks.lines().count(), turn, "{file:?} {amend}");
        };

        // 1. 신원이 있는 저장소
        assert_starts(None, false, 1);
        assert_starts(Some("base.txt"), false, 1);
        assert_starts(Some("new.txt"), false, 2);
        assert_starts(None, true, 2);
        assert_starts(Some("base.txt"), true, 2);

        // 2. 이름만 있거나 아무것도 없는 설정
        let identity = || {
            let show = git_args(&["show", "-s", "--format=%an|%ae|%cn|%ce", "HEAD"]);
            run_git(&dir, &show).unwrap().trim().to_string()
        };
        let fallback = "rust-fs-mcp@example.invalid";
        for (key, name) in [("user.email", "Scope Tester"), ("user.name", "rust-fs-mcp")] {
            run_git(&dir, &git_args(&["config", "--unset", key])).unwrap();
            assert_starts(Some("base.txt"), false, 3);
            assert_eq!(identity(), format!("{name}|{fallback}|{name}|{fallback}"));
            assert_starts(None, true, 2);
            assert_eq!(identity(), format!("{name}|{fallback}|{name}|{fallback}"));
        }
    }
    #[test]
    fn a_commit_without_an_identity_runs_its_hook_once_in_every_state() {
        let fallback = "rust-fs-mcp <rust-fs-mcp@example.invalid>";
        let env_author = [
            ("GIT_AUTHOR_NAME", "Env"),
            ("GIT_AUTHOR_EMAIL", "env@example.invalid"),
        ];
        let env_committer = [
            ("GIT_COMMITTER_NAME", "Env"),
            ("GIT_COMMITTER_EMAIL", "env@example.invalid"),
        ];
        let env = "Env <env@example.invalid>";
        let side = "Side <side@example.invalid>";
        for (state, envs, author, committer) in [
            ("cherry-pick", &[][..], side, fallback),
            ("reftable", &[], side, fallback),
            ("rebase", &[], fallback, fallback),
            ("merge", &[], fallback, fallback),
            ("revert", &[], fallback, fallback),
            (".git/config", &[], side, fallback),
            (".git/global", &[], side, fallback),
            (".git/included", &[], side, fallback),
            ("", &env_author, env, fallback),
            ("", &env_committer, fallback, env),
        ] {
            // 1. 충돌을 푼 작업 트리
            let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-state");
            let git = |args: &[&str]| run_git(&dir, &git_args(args));
            git(&["checkout", "-qb", "side"]).unwrap();
            std::fs::write(dir.join("base.txt"), "side\n").unwrap();
            git(&["commit", "-qam", "test: side", "--author", side]).unwrap();
            git(&["checkout", "-q", "-"]).unwrap();
            std::fs::write(dir.join("base.txt"), "main\n").unwrap();
            git(&["commit", "-qam", "test: main"]).unwrap();
            let is_reftable = state == "reftable";
            // 옛 git 에 없는 참조 형식
            if is_reftable && git(&["refs", "migrate", "--ref-format=reftable"]).is_err() {
                let _ = std::fs::remove_dir_all(&dir);
                continue;
            }
            // 작성자만 적은 설정 파일
            if state.starts_with(".git/") {
                let email = "side@example.invalid";
                git(&["config", "--file", state, "author.name", "Side"]).unwrap();
                git(&["config", "--file", state, "author.email", email]).unwrap();
            } else if !state.is_empty() {
                let command = if is_reftable { "cherry-pick" } else { state };
                assert!(git(&[command, "side"]).is_err(), "{state}");
            }
            if state == ".git/included" {
                git(&["config", "include.path", "included"]).unwrap();
            }
            std::fs::write(dir.join("base.txt"), "resolved\n").unwrap();
            git(&["add", "base.txt"]).unwrap();

            // 2. 신원 없는 커밋
            git(&["config", "--unset", "user.name"]).unwrap();
            git(&["config", "--unset", "user.email"]).unwrap();
            write_hook(&dir, "pre-commit", "echo ran >> .git/hook-runs");
            run_child_test(&dir, "commit_state_child_run", envs);
            let hooks = std::fs::read_to_string(dir.join(".git/hook-runs")).unwrap();
            assert_eq!(hooks.lines().count(), 1, "{state} {envs:?}");
            let landed = git(&["show", "-s", "--format=%an <%ae>|%cn <%ce>", "HEAD"]).unwrap();
            assert_eq!(landed.trim(), format!("{author}|{committer}"), "{state}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
    #[test]
    #[ignore = "child process of a_commit_without_an_identity_runs_its_hook_once_in_every_state"]
    fn commit_state_child_run() {
        let path = std::env::var("RFM_GIT_CHILD_PATH").unwrap();
        let landed =
            handle_commit_git_staged(&json!({ "path": path, "message": "test: resolved" }));
        assert!(!landed.is_error, "{landed:?}");
    }
    #[test]
    fn a_message_longer_than_a_command_line_is_committed() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-long-message");
        let message = format!("test: long\n\n{}", "# 본문 \"줄\"\n".repeat(20_000));
        std::fs::write(dir.join("message.txt"), &message).unwrap();
        let args = json!({
            "path": dir.display().to_string(),
            "messagePath": dir.join("message.txt").display().to_string(),
            "allowEmpty": true
        });
        for handler in [handle_commit_git_staged, handle_amend_git_commit] {
            let landed = handler(&args);
            assert!(!landed.is_error, "{landed:?}");
            let raw = run_git(&dir, &git_args(&["cat-file", "commit", "HEAD"])).unwrap();
            assert_eq!(raw.split_once("\n\n").unwrap().1, message);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn commit_files_to_stage_isolates_existing_staged() {
        // filesToStage 커밋이 기존 staged 항목을 함께 커밋하면 안 된다
        // (실사용 피드백: staged 오염 때문에 shell git으로 폴백하던 건).
        let dir = temp_repo("rust-fs-mcp-only");
        run_git(&dir, &git_args(&["config", "user.name", "Only Tester"])).unwrap();
        run_git(
            &dir,
            &git_args(&["config", "user.email", "only@example.com"]),
        )
        .unwrap();
        std::fs::write(dir.join("staged.txt"), "staged").unwrap();
        run_git(&dir, &git_args(&["add", "--", "staged.txt"])).unwrap();
        std::fs::write(dir.join("target.txt"), "target").unwrap();
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: isolated commit",
            "filesToStage": ["target.txt"]
        }));
        assert!(!commit.is_error, "{commit:?}");
        let files = run_git(
            &dir,
            &git_args(&["show", "--name-only", "--format=", "HEAD"]),
        )
        .unwrap();
        assert_eq!(files.trim(), "target.txt");
        let status = run_git(&dir, &git_args(&["status", "--porcelain"])).unwrap();
        assert!(status.contains("A  staged.txt"), "{status}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn amend_files_to_stage_isolates_existing_staged() {
        let dir = temp_repo("rust-fs-mcp-amend-only");
        run_git(&dir, &git_args(&["config", "user.name", "Only Tester"])).unwrap();
        run_git(
            &dir,
            &git_args(&["config", "user.email", "only@example.com"]),
        )
        .unwrap();
        std::fs::write(dir.join("base.txt"), "base").unwrap();
        let base = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: base commit",
            "filesToStage": ["base.txt"]
        }));
        assert!(!base.is_error, "{base:?}");
        std::fs::write(dir.join("staged.txt"), "staged").unwrap();
        run_git(&dir, &git_args(&["add", "--", "staged.txt"])).unwrap();
        std::fs::write(dir.join("base.txt"), "amended").unwrap();
        let amend = handle_amend_git_commit(&json!({
            "path": dir.display().to_string(),
            "filesToStage": ["base.txt"]
        }));
        assert!(!amend.is_error, "{amend:?}");
        let files = run_git(
            &dir,
            &git_args(&["show", "--name-only", "--format=", "HEAD"]),
        )
        .unwrap();
        assert_eq!(files.trim(), "base.txt");
        let status = run_git(&dir, &git_args(&["status", "--porcelain"])).unwrap();
        assert!(status.contains("A  staged.txt"), "{status}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn amend_refreshes_commit_date() {
        // git commit --amend 는 기본으로 author date 를 원래 커밋 시각으로 보존한다.
        // amend 결과 커밋 시간은 amend 시각이어야 한다(--date=now 주입 검증).
        let dir = temp_repo("rust-fs-mcp-amend-date");
        run_git(&dir, &git_args(&["config", "user.name", "Date Tester"])).unwrap();
        run_git(
            &dir,
            &git_args(&["config", "user.email", "date@example.com"]),
        )
        .unwrap();
        std::fs::write(dir.join("a.txt"), "x").unwrap();
        run_git(&dir, &git_args(&["add", "--", "a.txt"])).unwrap();
        run_git(
            &dir,
            &git_args(&[
                "commit",
                "--date=2000-01-01T00:00:00+0000",
                "-m",
                "test: old date",
            ]),
        )
        .unwrap();
        let amend = handle_amend_git_commit(&json!({ "path": dir.display().to_string() }));
        assert!(!amend.is_error, "{amend:?}");
        let dated = run_git(
            &dir,
            &git_args(&["show", "-s", "--format=%ad", "--date=iso-strict", "HEAD"]),
        )
        .unwrap();
        assert!(!dated.trim().starts_with("2000-01-01"), "{dated}");

        // commit-git-staged 의 amend 플래그 경로도 같은 시간 갱신 계약을 지켜야 한다.
        run_git(
            &dir,
            &git_args(&[
                "commit",
                "--amend",
                "--no-edit",
                "--date=2000-01-01T00:00:00+0000",
            ]),
        )
        .unwrap();
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: amend via commit flag",
            "amend": true
        }));
        assert!(!commit.is_error, "{commit:?}");
        let dated = run_git(
            &dir,
            &git_args(&["show", "-s", "--format=%ad", "--date=iso-strict", "HEAD"]),
        )
        .unwrap();
        assert!(!dated.trim().starts_with("2000-01-01"), "{dated}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn optional_commit_message_absent_yields_none() {
        assert_eq!(optional_commit_message(&json!({})).unwrap(), None);
        assert_eq!(
            optional_commit_message(&json!({ "message": "feat: add x" })).unwrap(),
            Some("feat: add x".to_string())
        );
    }
    #[test]
    fn head_oid_subject_reads_oid_and_subject_in_one_show() {
        // rev-parse + show 이중 스폰을 show 1회로 합친 경로: oid 와 subject 모두 채워짐.
        let dir = temp_repo("rust-fs-mcp-headprobe");
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: head probe subject",
            "allowEmpty": true
        }));
        assert!(!commit.is_error, "{commit:?}");
        let (oid, subject) = head_oid_subject(&dir);
        assert!(
            !oid.is_empty() && oid.chars().all(|ch| ch.is_ascii_hexdigit()),
            "{oid}"
        );
        assert_eq!(subject, "test: head probe subject");
        let structured = commit.structured.unwrap();
        assert_eq!(structured["oid"].as_str().unwrap(), oid);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn signature_text_stays_out_of_the_commit_probe() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-signed-head");
        // 1. 서명 헤더를 단 HEAD 와 늘 성공하는 검증 프로그램
        let plain = run_git(&dir, &git_args(&["cat-file", "commit", "HEAD"])).unwrap();
        let (headers, message) = plain.split_once("\n\n").unwrap();
        let signature = "-----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----";
        std::fs::write(
            dir.join("signed"),
            format!("{headers}\ngpgsig {signature}\n\n{message}"),
        )
        .unwrap();
        let write = git_args(&["hash-object", "-t", "commit", "-w", "signed"]);
        let oid = run_git(&dir, &write).unwrap().trim().to_string();
        let script = "#!/bin/sh\necho 'gpg: Good signature from t' >&2\nprintf '\\n[GNUPG:] GOODSIG 1 t\\n'\n";
        let program = dir.join("verify.sh");
        std::fs::write(&program, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&program, mode).unwrap();
        }
        let program = program.display().to_string().replace('\\', "/");
        for args in [
            &["config", "gpg.program", &program][..],
            &["config", "log.showSignature", "true"],
            &["update-ref", "-m", "commit: signed", "HEAD", &oid],
        ] {
            run_git(&dir, &git_args(args)).unwrap();
        }
        // git 자신은 서명 글을 표준 출력 앞에 붙인다
        let shown = run_git(&dir, &git_args(&["show", "-s", "--format=%H", "HEAD"])).unwrap();
        assert!(shown.contains("Good signature"), "{shown}");

        // 2. 도구가 읽는 값
        assert_eq!(
            head_oid_subject(&dir),
            (oid.clone(), "test: base".to_string())
        );
        assert!(head_commit_is_new(&dir, 0, false));
        let show = handle_show_git_revision(
            &json!({ "path": dir.display().to_string(), "object": "HEAD" }),
        );
        let text = show.content[0]["text"].as_str().unwrap();
        assert!(text.starts_with(&format!("commit {oid}\nAuthor")), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn amend_without_commits_reports_no_commits_before_input_errors() {
        let dir = temp_repo("rust-fs-mcp-amend-empty");
        let path = dir.display().to_string();
        let cases = [
            json!({ "path": path }),
            json!({ "path": path, "author": { "name": "A" }, "resetAuthor": true }),
            json!({ "path": path, "message": "not conventional" }),
            json!({ "path": path, "filesToStage": ["missing.txt"] }),
        ];
        for args in &cases {
            let result = handle_amend_git_commit(args);
            assert!(result.is_error, "{args}");
            let text = result.content[0]["text"].as_str().unwrap_or_default();
            assert!(text.contains("no commits yet"), "{args}: {text}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn commit_takes_the_file_of_the_requested_folder() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-sub");
        for name in ["base.txt", "both.txt", "s/both.txt"] {
            std::fs::write(dir.join(name), "two\n").unwrap();
        }
        let sub = dir.join("s").display().to_string();
        let commit = |name: &str| {
            handle_commit_git_staged(
                &json!({ "path": sub, "message": "test: sub", "filesToStage": [name] }),
            )
        };
        let refused = commit("base.txt");
        assert!(refused.is_error, "{refused:?}");
        let taken = commit("both.txt");
        assert!(!taken.is_error, "{taken:?}");
        assert_eq!(committed_names(&dir), ["s/both.txt"]);

        // amend 도 같은 기준
        std::fs::write(dir.join("s/a.txt"), "two\n").unwrap();
        let amend =
            |name: &str| handle_amend_git_commit(&json!({ "path": sub, "filesToStage": [name] }));
        assert!(amend("base.txt").is_error);
        assert!(!amend("a.txt").is_error);
        assert_eq!(committed_names(&dir), ["s/a.txt", "s/both.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_whole_folder_name_takes_its_new_files_too() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-whole");
        let sub = dir.join("s");
        let root = dir.display().to_string();
        let whole = root.as_str();
        // (요청 폴더, 이름, 추적 중인 파일도 바뀜, amend)
        let cases = [
            (&dir, ".", true, false),
            (&dir, ".", false, false),
            (&dir, ".", true, true),
            (&dir, ".", false, true),
            (&dir, whole, true, false),
            (&dir, whole, false, true),
            (&sub, whole, true, true),
            (&sub, whole, false, false),
            (&sub, "..", true, false),
            (&sub, ".", false, false),
        ];
        for (turn, (folder, name, is_edited, amend)) in cases.into_iter().enumerate() {
            let mut files = vec![format!("s/new{turn}.txt")];
            if name != "." || folder == &dir {
                files.insert(0, format!("new{turn}.txt"));
            }
            if is_edited {
                files.insert(0, "base.txt".to_string());
                files.insert(2, "s/a.txt".to_string());
            }
            for file in &files {
                std::fs::write(dir.join(file), format!("{turn}\n")).unwrap();
            }
            let mut args = json!({ "path": folder, "filesToStage": [name] });
            let result = if amend {
                let empty = git_args(&["commit", "-q", "--allow-empty", "-m", "test: top"]);
                run_git(&dir, &empty).unwrap();
                handle_amend_git_commit(&args)
            } else {
                args["message"] = json!("test: whole");
                handle_commit_git_staged(&args)
            };
            assert!(!result.is_error, "{turn}: {result:?}");
            assert_eq!(committed_names(&dir), files, "{turn}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn commit_takes_an_existing_name_literally() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-literal");
        for name in ["i.tsx", "[id].tsx"] {
            std::fs::write(dir.join(name), "x\n").unwrap();
        }
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: route",
            "filesToStage": ["[id].tsx"]
        }));
        assert!(!commit.is_error, "{commit:?}");
        assert_eq!(committed_names(&dir), ["[id].tsx"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn refused_commit_leaves_the_index_alone() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-refused");
        let path = dir.display().to_string();
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        std::fs::create_dir_all(dir.join("d")).unwrap();
        std::fs::write(dir.join("d/n.txt"), "x\n").unwrap();
        std::fs::write(dir.join("staged.txt"), "x\n").unwrap();
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        std::fs::remove_file(dir.join("s/a.txt")).unwrap();
        run_git(&dir, &git_args(&["add", "staged.txt"])).unwrap();
        let status = || run_git(&dir, &git_args(&["status", "--porcelain"])).unwrap();
        let before = status();
        let files = json!(["new.txt", "d", "base.txt", "s/a.txt"]);

        // 1. 메시지 거부
        for message in ["bad header", "nope: "] {
            let args = json!({ "path": path, "message": message, "filesToStage": files });
            assert!(handle_commit_git_staged(&args).is_error);
            assert!(handle_amend_git_commit(&args).is_error);
            assert_eq!(status(), before, "{message}");
        }
        // 2. 없는 파일
        let args =
            json!({ "path": path, "message": "test: x", "filesToStage": ["new.txt", "none.txt"] });
        assert!(handle_commit_git_staged(&args).is_error);
        assert_eq!(status(), before);

        // 3. 훅 거부
        write_hook(&dir, "pre-commit", "exit 1");
        let mut args = json!({ "path": path, "message": "test: x", "filesToStage": files });
        assert!(handle_commit_git_staged(&args).is_error);
        assert!(handle_amend_git_commit(&args).is_error);
        assert_eq!(status(), before);

        // 4. 같은 목록의 정상 커밋
        args["noVerify"] = json!(true);
        let commit = handle_commit_git_staged(&args);
        assert!(!commit.is_error, "{commit:?}");
        assert_eq!(
            committed_names(&dir),
            ["base.txt", "d/n.txt", "new.txt", "s/a.txt"]
        );
        assert_eq!(status().trim(), "A  staged.txt");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn refused_commit_of_a_renamed_file_leaves_the_index_alone() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-rename");
        let path = dir.display().to_string();
        let body = "one line\n".repeat(50);
        for name in ["옛 이름.txt", "kept.txt"] {
            std::fs::write(dir.join(name), &body).unwrap();
        }
        run_git(&dir, &git_args(&["add", "."])).unwrap();
        run_git(&dir, &git_args(&["commit", "-qm", "test: names"])).unwrap();
        // 이름 변경과 복사
        std::fs::rename(dir.join("옛 이름.txt"), dir.join("새 이름.txt")).unwrap();
        std::fs::write(dir.join("kept.txt"), format!("{body}more\n")).unwrap();
        std::fs::write(dir.join("복사본.txt"), &body).unwrap();
        let index = || {
            let listing = run_git(&dir, &git_args(&["ls-files", "--stage", "-z"])).unwrap();
            let status = git_args(&["status", "--porcelain", "-z", "--no-renames"]);
            (listing, run_git(&dir, &status).unwrap())
        };
        let before = index();
        write_hook(&dir, "pre-commit", "exit 1");
        let mut args = json!({ "path": path, "message": "test: x", "filesToStage": ["."] });
        for renames in ["true", "copies"] {
            run_git(&dir, &git_args(&["config", "diff.renames", renames])).unwrap();
            assert!(handle_commit_git_staged(&args).is_error);
            assert_eq!(index(), before, "commit {renames}");
            assert!(handle_amend_git_commit(&args).is_error);
            assert_eq!(index(), before, "amend {renames}");
        }
        args["noVerify"] = json!(true);
        let commit = handle_commit_git_staged(&args);
        assert!(!commit.is_error, "{commit:?}");
        assert_eq!(index().1, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn commit_and_amend_take_more_names_than_a_command_line() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-many");
        let names: Vec<String> = (0..1500)
            .map(|index| format!("generated-file-with-a-long-name-{index:05}.txt"))
            .collect();
        let path = dir.display().to_string();
        for text in ["one", "two"] {
            for name in &names {
                std::fs::write(dir.join(name), text).unwrap();
            }
            let args = json!({ "path": path, "message": "test: many", "filesToStage": names });
            let result = if text == "one" {
                handle_commit_git_staged(&args)
            } else {
                handle_amend_git_commit(&args)
            };
            assert!(!result.is_error, "{result:?}");
            assert_eq!(committed_names(&dir).len(), 1500);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn message_file_drops_its_bom_and_a_missing_one_names_its_neighbor() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-bom");
        let root = dir.display().to_string();
        let message = dir.join("message.txt");
        std::fs::write(&message, "\u{FEFF}feat: 한글 제목\r\n\r\nbody\r\n").unwrap();
        let args = json!({
            "path": root, "messagePath": message.display().to_string(), "allowEmpty": true
        });
        for handler in [handle_commit_git_staged, handle_amend_git_commit] {
            let result = handler(&args);
            assert!(!result.is_error, "{result:?}");
            let subject = run_git(&dir, &git_args(&["show", "-s", "--format=%s", "HEAD"])).unwrap();
            assert_eq!(subject.trim(), "feat: 한글 제목");
        }

        // 오프셋은 BOM 을 센 글자 위치 그대로
        let args = json!({ "messagePath": message.display().to_string(), "messageOffset": 1 });
        assert!(commit_message(&args).unwrap().starts_with("feat: "));

        let missing = dir.join("mesage.txt");
        let args = json!({ "messagePath": missing.display().to_string() });
        let error = commit_message(&args).unwrap_err();
        let expected = format!("Path does not exist: {}", missing.display());
        assert!(error.starts_with(&expected), "{error}");
        assert!(error.contains("message.txt"), "{error}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn commit_with_a_background_hook_child_returns_when_git_exits() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-hook");
        write_hook(&dir, "post-commit", "sleep 15 &");
        let started = std::time::Instant::now();
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: hook",
            "allowEmpty": true
        }));
        assert!(!commit.is_error, "{commit:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn head_probe_accepts_only_a_commit_of_this_run() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-head-probe");
        let recorded = run_git(&dir, &git_args(&["show", "-s", "--format=%ct", "HEAD"])).unwrap();
        let recorded: u64 = recorded.trim().parse().unwrap();
        assert!(head_commit_is_new(&dir, recorded, false));
        assert!(!head_commit_is_new(&dir, recorded + 1, false));
        assert!(!head_commit_is_new(&dir, recorded, true));
        run_git(&dir, &git_args(&["commit", "--amend", "--no-edit"])).unwrap();
        assert!(head_commit_is_new(&dir, recorded, true));
        assert!(!head_commit_is_new(&dir, recorded, false));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_head_moved_without_a_commit_is_not_reported_as_one() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-head-moved");
        let empty = git_args(&["commit", "-q", "--allow-empty", "-m", "test: next"]);
        run_git(&dir, &empty).unwrap();
        assert!(head_commit_is_new(&dir, 0, false));
        run_git(&dir, &git_args(&["reset", "-q", "--hard", "HEAD~1"])).unwrap();
        assert!(!head_commit_is_new(&dir, 0, false));
        assert!(!head_commit_is_new(&dir, 0, true));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_commit_whose_index_write_failed_is_reported() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-index-lost");
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        // git 이 커밋을 기록한 뒤 인덱스 잠금 파일이 사라진 상태
        let script = "[ \"$1\" = committed ] && rm -f .git/index.lock\nexit 0";
        write_hook(&dir, "reference-transaction", script);
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: index lost",
            "filesToStage": ["base.txt"]
        }));
        assert!(!commit.is_error, "{commit:?}");
        let text = commit.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains("The commit exists, but git did not finish"),
            "{text}"
        );
        assert_eq!(committed_names(&dir), ["base.txt"]);
        let status = run_git(&dir, &git_args(&["status", "--porcelain"])).unwrap();
        assert_eq!(status, "");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_hook_failure_after_the_commit_leaves_a_current_index() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-late-hook");
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "new\n").unwrap();
        std::fs::write(dir.join("both.txt"), "staged\n").unwrap();
        run_git(&dir, &git_args(&["add", "both.txt"])).unwrap();
        // 브랜치 이동 뒤의 참조 변경만 거절
        let script =
            "[ -f .git/moved ] && exit 1\n[ \"$1\" = committed ] && : > .git/moved\nexit 0";
        write_hook(&dir, "reference-transaction", script);
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: late hook",
            "filesToStage": ["base.txt", "new.txt"]
        }));
        assert!(!commit.is_error, "{commit:?}");
        let text = commit.content[0]["text"].as_str().unwrap();
        assert!(text.contains("index was then updated"), "{text}");
        assert_eq!(committed_names(&dir), ["base.txt", "new.txt"]);
        let status = run_git(&dir, &git_args(&["status", "--porcelain"])).unwrap();
        assert_eq!(status, "M  both.txt\n");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn an_index_that_stays_behind_names_its_repair() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-behind");
        let scope = open_scope(&json!({ "path": dir.display().to_string() })).unwrap();
        // 커밋 뒤에도 인덱스는 커밋 전 항목
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        let index = dir.join(".git/index");
        let old_bytes = std::fs::read(&index).unwrap();
        let old_index = run_git(&dir, &git_args(&["ls-files", "-s", "-z"])).unwrap();
        run_git(&dir, &git_args(&["commit", "-qam", "test: two"])).unwrap();
        std::fs::write(&index, old_bytes).unwrap();
        std::fs::write(dir.join(".git/index.lock"), "").unwrap();
        let specs = ["base.txt".to_string(), "s".to_string()];
        let note = finish_commit(&scope, &specs, Some(&old_index), &[None, None, None]);
        assert!(note.contains("still behind the commit"), "{note}");
        assert!(note.contains("reset -- \"base.txt\" \"s\""), "{note}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn overlapping_long_names_and_an_unread_index_are_repaired() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-overlap");
        let scope = open_scope(&json!({ "path": dir.display().to_string() })).unwrap();
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        let index = dir.join(".git/index");
        let old_bytes = std::fs::read(&index).unwrap();
        let old_index = run_git(&dir, &git_args(&["ls-files", "-s", "-z"])).unwrap();
        run_git(&dir, &git_args(&["commit", "-qam", "test: two"])).unwrap();
        // 여러 묶음으로 나뉘어 같은 이름이 두 번 나오는 목록
        let long = std::iter::repeat_n(":(literal)base.txt".to_string(), 3_000);
        let specs = Vec::from_iter(long);
        for old_index in [Some(old_index.as_str()), None] {
            std::fs::write(&index, &old_bytes).unwrap();
            let note = finish_commit(&scope, &specs, old_index, &[None, None, None]);
            assert!(note.contains("was then updated"), "{note}");
            let staged = git_args(&["diff", "--cached", "--name-only"]);
            assert_eq!(run_git(&dir, &staged).unwrap(), "", "{old_index:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn work_set_aside_by_an_ended_merge_is_named() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-autostash");
        let scope = open_scope(&json!({ "path": dir.display().to_string() })).unwrap();
        for args in [
            &["checkout", "-q", "-b", "side"][..],
            &["commit", "-q", "--allow-empty", "-m", "test: side"],
            &["checkout", "-q", "-"],
        ] {
            run_git(&dir, &git_args(args)).unwrap();
        }
        std::fs::write(dir.join("base.txt"), "my work\n").unwrap();
        let merge = ["merge", "--no-commit", "--no-ff", "--autostash", "side"];
        run_git(&dir, &git_args(&merge)).unwrap();
        let note = finish_commit(&scope, &[], None, &state_marks(&dir));
        assert!(note.contains("stash pop"), "{note}");
        let stashes = run_git(&dir, &git_args(&["stash", "list"])).unwrap();
        assert_eq!(stashes.lines().count(), 1, "{stashes}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn an_earlier_commit_of_the_same_second_is_not_this_one() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-commit-same-second");
        let empty = git_args(&["commit", "-q", "--allow-empty", "-m", "test: earlier"]);
        run_git(&dir, &empty).unwrap();
        // 앞선 커밋의 기록 시각을 이 호출의 시작보다 뒤로
        let log = dir.join(".git/logs/HEAD");
        let entries = std::fs::read_to_string(&log).unwrap();
        let (kept, last) = entries.trim_end().rsplit_once('\n').unwrap();
        let (_, rest) = last.split_once("> ").unwrap();
        let time = rest.split(' ').next().unwrap();
        let later = last.replacen(&format!("> {time} "), "> 4000000000 ", 1);
        std::fs::write(&log, format!("{kept}\n{later}\n")).unwrap();
        assert!(head_commit_is_new(&dir, 3_999_999_999, false));

        // 커밋 뒤의 실패와 같은 문구로 거절하는 훅
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        let script = "echo 'the repository has been updated elsewhere' >&2\nexit 1";
        write_hook(&dir, "pre-commit", script);
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: refused",
            "filesToStage": ["base.txt"]
        }));
        assert!(commit.is_error, "{commit:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

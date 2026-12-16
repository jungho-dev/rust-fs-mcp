//! repo.rs
//! tools::git::repo
//!
//! git CLI runner, repository toplevel resolution with its cache, and shared git argument readers.
//!

use crate::core::config::ensure_path_allowed;
use crate::core::external::{ExternalTool, MAX_PIPE_BYTES, run_external};
use serde_json::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub(super) const GIT_TIMEOUT_MS: u64 = 120_000;

// 1. git runner ---------------------------------------------------------------
// Run a git command. On success (exit 0) returns stdout; on failure returns an stderr-based error.
pub(super) fn run_git(cwd: &Path, args: &[String]) -> Result<String, String> {
    let output = run_external(ExternalTool::Git, args, Some(cwd), Some(GIT_TIMEOUT_MS))?;
    if output.status_code == Some(0) {
        return Ok(output.stdout);
    }
    // 출력 상한 중단: 수집분 성공 처리
    if output.stdout_capped {
        return Ok(format!(
            "{}\n[git output capped at {} MiB by the server]",
            output.stdout,
            MAX_PIPE_BYTES / (1024 * 1024)
        ));
    }
    let detail = if output.stderr.trim().is_empty() {
        output.stdout.trim().to_string()
    } else {
        output.stderr.trim().to_string()
    };
    Err(format!(
        "git failed (code {:?}): {detail}",
        output.status_code
    ))
}
pub(super) fn git_args(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|part| part.to_string()).collect()
}
// 2. Repository resolution ----------------------------------------------------
// Resolve the repository location from the required path argument.
fn resolve_repo_path(args: &Value) -> Result<PathBuf, String> {
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        let resolved = ensure_path_allowed(path)?;
        // If a file path is supplied use its parent directory as the git invocation cwd.
        if resolved.is_file() {
            return Ok(resolved.parent().map(Path::to_path_buf).unwrap_or(resolved));
        }
        return Ok(resolved);
    }
    Err("path is required".to_string())
}
static TOPLEVEL_CACHE: OnceLock<Mutex<HashMap<PathBuf, PathBuf>>> = OnceLock::new();

fn toplevel_cache() -> &'static Mutex<HashMap<PathBuf, PathBuf>> {
    TOPLEVEL_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}
// A usable git dir has the standard layout (HEAD file + objects/ + refs/) or a linked worktree gitdir (HEAD + commondir file).
fn usable_git_dir(dir: &Path) -> bool {
    dir.join("HEAD").is_file()
        && ((dir.join("objects").is_dir() && dir.join("refs").is_dir())
            || dir.join("commondir").is_file())
}
// Render a walked toplevel the way `git rev-parse --show-toplevel` prints it: real path, `/` separators, no verbatim prefix.
fn git_toplevel_form(dir: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(dir).ok()?;
    if !cfg!(windows) {
        return Some(real);
    }
    let plain = real.to_str()?.strip_prefix(r"\\?\")?;
    // git prints UNC shares in its own form; the spawn decides those.
    if plain.starts_with(r"UNC\") {
        return None;
    }
    Some(PathBuf::from(plain.replace('\\', "/")))
}
// Resolve the toplevel by walking ancestors for a usable .git marker; None means the caller falls back to the rev-parse spawn.
fn resolve_toplevel_by_walk(path: &Path) -> Option<PathBuf> {
    // GIT_DIR / GIT_WORK_TREE / GIT_CEILING_DIRECTORIES can redirect git; never guess then.
    let env_redirects = ["GIT_DIR", "GIT_WORK_TREE", "GIT_CEILING_DIRECTORIES"]
        .iter()
        .any(|name| std::env::var_os(name).is_some());
    if env_redirects {
        return None;
    }
    for ancestor in path.ancestors() {
        // Bare layout or a git-dir interior (HEAD + objects/ + refs/, or HEAD + commondir file): ambiguous, spawn decides.
        if usable_git_dir(ancestor) {
            return None;
        }
        let marker = ancestor.join(".git");
        let marker_metadata = match std::fs::symlink_metadata(&marker) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        if marker_metadata.is_dir() {
            if !usable_git_dir(&marker) {
                return None;
            }
            return git_toplevel_form(ancestor);
        }
        if !marker.is_file() {
            return None;
        }
        let gitfile = match std::fs::read_to_string(&marker) {
            Ok(gitfile) => gitfile,
            Err(_) => return None,
        };
        let gitdir_text = gitfile.strip_prefix("gitdir:")?.trim();
        if gitdir_text.is_empty() {
            return None;
        }
        let declared = Path::new(gitdir_text);
        let gitdir_path = if declared.is_absolute() {
            declared.to_path_buf()
        } else {
            ancestor.join(declared)
        };
        if !gitdir_path.is_dir() || !usable_git_dir(&gitdir_path) {
            return None;
        }
        return git_toplevel_form(ancestor);
    }
    None
}
pub(super) fn open_repo(args: &Value) -> Result<PathBuf, String> {
    let path = resolve_repo_path(args)?;
    // 도구 호출마다 들던 rev-parse 스폰 1회를 절약하는 toplevel 캐시.
    // .git 마커가 사라지면(삭제·이동) 무효화하고 다시 해석한다.
    let cached = toplevel_cache().lock().unwrap().get(&path).cloned();
    if let Some(cached) = cached {
        if cached.join(".git").exists() {
            return Ok(cached);
        }
        toplevel_cache().lock().unwrap().remove(&path);
    }
    // 없는 경로 (기동 오류 구분)
    if !path.exists() {
        return Err(format!("Path does not exist: {}", path.display()));
    }
    // 스폰 없는 조상 탐색으로 해석; 애매하면 아래 rev-parse 스폰으로 폴백한다.
    if let Some(worktree) = resolve_toplevel_by_walk(&path) {
        toplevel_cache()
            .lock()
            .unwrap()
            .insert(path.clone(), worktree.clone());
        return Ok(worktree);
    }
    let toplevel = match run_git(&path, &git_args(&["rev-parse", "--show-toplevel"])) {
        Ok(toplevel) => toplevel,
        // git 보고 저장소 아님 (git 2.56.0에서 끊긴 gitfile 포인터를 별도 문구로 보고함 확인)
        Err(error)
            if [
                "not a git repository",
                "gitfile does not point to a valid repository",
            ]
            .iter()
            .any(|marker| error.to_ascii_lowercase().contains(marker)) =>
        {
            return Err(format!("Not a git repository: {}", path.display()));
        }
        // 실제 실패 원인 전달
        Err(error) => {
            return Err(format!(
                "Cannot open the git repository at {}: {error}",
                path.display()
            ));
        }
    };
    let worktree = toplevel.trim();
    if worktree.is_empty() {
        return Err(format!("Not a git repository: {}", path.display()));
    }
    let worktree = PathBuf::from(worktree);
    toplevel_cache()
        .lock()
        .unwrap()
        .insert(path, worktree.clone());
    Ok(worktree)
}
// 3. Argument readers ---------------------------------------------------------
pub(super) fn string_array(args: &Value, key: &str) -> Option<Vec<String>> {
    args.get(key).and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect()
    })
}
// 4. Test fixtures ------------------------------------------------------------
#[cfg(test)]
pub(super) fn temp_repo(prefix: &str) -> std::path::PathBuf {
    let dir = std::env::current_dir()
        .unwrap()
        .join("target")
        .join(format!(
            "{prefix}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    std::fs::create_dir_all(&dir).unwrap();
    run_git(&dir, &git_args(&["init"])).unwrap();
    dir
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn walk_fixture_root(label: &str) -> PathBuf {
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }
    #[test]
    fn open_repo_caches_and_invalidates_toplevel() {
        let dir = temp_repo("rust-fs-mcp-tlcache");
        let args = json!({ "path": dir.display().to_string() });
        let first = open_repo(&args).unwrap();
        let second = open_repo(&args).unwrap();
        assert_eq!(first, second);
        // .git 마커가 사라지면 캐시를 버리고 다시 해석해야 한다(상위 리포로 폴백).
        let moved = dir.join(".git-moved");
        std::fs::rename(dir.join(".git"), &moved).unwrap();
        let reresolved = open_repo(&args).unwrap();
        assert_ne!(reresolved, first);
        std::fs::rename(&moved, dir.join(".git")).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn open_repo_keeps_git_verdict_and_surfaces_other_failures() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("rust-fs-mcp-openrepo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let open = |name: &str, gitfile: Option<&str>| {
            let path = dir.join(name);
            if let Some(gitfile) = gitfile {
                std::fs::create_dir_all(&path).unwrap();
                std::fs::write(path.join(".git"), gitfile).unwrap();
            }
            let opened = open_repo(&json!({ "path": path.display().to_string() }));
            (path, opened.unwrap_err())
        };
        // 1. git 보고 저장소 아님
        let pointer = format!("gitdir: {}\n", dir.join("no-gitdir").display());
        let (path, error) = open("dangling", Some(&pointer));
        assert_eq!(error, format!("Not a git repository: {}", path.display()));

        // 2. git 실패 원문 전달
        let (path, error) = open("broken", Some("garbage\n"));
        let prefix = format!("Cannot open the git repository at {}: ", path.display());
        assert!(error.starts_with(&prefix), "{error}");
        assert!(error.contains("git failed (code Some(128))"), "{error}");
        assert!(error.contains("invalid gitfile format"), "{error}");

        // 3. 없는 경로
        let (path, error) = open("missing", None);
        assert_eq!(error, format!("Path does not exist: {}", path.display()));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn open_repo_walk_matches_rev_parse_output() {
        let dir = temp_repo("rust-fs-mcp-walkform");
        let sub = dir.join("src").join("deep");
        std::fs::create_dir_all(&sub).unwrap();
        let spawned = run_git(&sub, &git_args(&["rev-parse", "--show-toplevel"])).unwrap();
        let walked = resolve_toplevel_by_walk(&sub).unwrap();
        assert_eq!(walked.to_string_lossy(), spawned.trim());
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn init_git_dir(dir: &Path) {
        std::fs::create_dir(dir).unwrap();
        std::fs::write(dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir(dir.join("objects")).unwrap();
        std::fs::create_dir(dir.join("refs")).unwrap();
    }
    #[test]
    fn open_repo_walk_finds_nearest_marker() {
        let root = walk_fixture_root("walknearest");
        init_git_dir(&root.join(".git"));
        let plain_sub = root.join("src").join("deep");
        std::fs::create_dir_all(&plain_sub).unwrap();
        assert_eq!(
            resolve_toplevel_by_walk(&plain_sub).as_deref(),
            Some(root.as_path())
        );
        let opened = open_repo(&json!({ "path": plain_sub.display().to_string() })).unwrap();
        assert_eq!(opened, root);
        let inner = root.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        init_git_dir(&inner.join(".git"));
        let inner_sub = inner.join("src");
        std::fs::create_dir(&inner_sub).unwrap();
        assert_eq!(
            resolve_toplevel_by_walk(&inner_sub).as_deref(),
            Some(inner.as_path())
        );
        let opened = open_repo(&json!({ "path": inner_sub.display().to_string() })).unwrap();
        assert_eq!(opened, inner);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn open_repo_walk_follows_gitfile_marker() {
        let root = walk_fixture_root("walkgitfile");
        let gitdir = root.join("gitdir-target");
        init_git_dir(&gitdir);
        let worktree = root.join("wt");
        let worktree_sub = worktree.join("sub");
        std::fs::create_dir_all(&worktree_sub).unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        assert_eq!(
            resolve_toplevel_by_walk(&worktree_sub).as_deref(),
            Some(worktree.as_path())
        );
        let opened = open_repo(&json!({ "path": worktree_sub.display().to_string() })).unwrap();
        assert_eq!(opened, worktree);
        let relative_wt = root.join("wt-relative");
        std::fs::create_dir(&relative_wt).unwrap();
        std::fs::write(relative_wt.join(".git"), "gitdir: ../gitdir-target\n").unwrap();
        assert_eq!(
            resolve_toplevel_by_walk(&relative_wt).as_deref(),
            Some(relative_wt.as_path())
        );
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn open_repo_walk_falls_back_when_ambiguous() {
        let root = walk_fixture_root("walkfallback");
        let dangling = root.join("dangling");
        std::fs::create_dir(&dangling).unwrap();
        std::fs::write(
            dangling.join(".git"),
            format!("gitdir: {}\n", root.join("missing-target").display()),
        )
        .unwrap();
        assert_eq!(resolve_toplevel_by_walk(&dangling), None);
        let error = open_repo(&json!({ "path": dangling.display().to_string() })).unwrap_err();
        assert_eq!(
            error,
            format!("Not a git repository: {}", dangling.display())
        );
        let garbage = root.join("garbage");
        std::fs::create_dir(&garbage).unwrap();
        std::fs::write(garbage.join(".git"), "garbage\n").unwrap();
        assert_eq!(resolve_toplevel_by_walk(&garbage), None);
        // Empty or partial .git dirs are not repositories; git rejects them too, so the walk must not accept them.
        let empty_marker = root.join("empty-marker");
        std::fs::create_dir(&empty_marker).unwrap();
        std::fs::create_dir(empty_marker.join(".git")).unwrap();
        assert_eq!(resolve_toplevel_by_walk(&empty_marker), None);
        let head_only = root.join("head-only");
        std::fs::create_dir(&head_only).unwrap();
        std::fs::create_dir(head_only.join(".git")).unwrap();
        std::fs::write(
            head_only.join(".git").join("HEAD"),
            "ref: refs/heads/main\n",
        )
        .unwrap();
        assert_eq!(resolve_toplevel_by_walk(&head_only), None);
        // A gitfile must point at a usable gitdir, not merely an existing directory.
        let empty_target = root.join("empty-target");
        std::fs::create_dir(&empty_target).unwrap();
        let bad_pointer = root.join("bad-pointer");
        std::fs::create_dir(&bad_pointer).unwrap();
        std::fs::write(
            bad_pointer.join(".git"),
            format!("gitdir: {}\n", empty_target.display()),
        )
        .unwrap();
        assert_eq!(resolve_toplevel_by_walk(&bad_pointer), None);
        let bare = root.join("bare.git");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        std::fs::create_dir_all(bare.join("refs")).unwrap();
        std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let bare_sub = bare.join("sub");
        std::fs::create_dir(&bare_sub).unwrap();
        assert_eq!(resolve_toplevel_by_walk(&bare_sub), None);
        let _ = std::fs::remove_dir_all(&root);
        let outside_root = std::env::temp_dir().join(format!(
            "rust-fs-mcp-nomarker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let outside_sub = outside_root.join("sub");
        std::fs::create_dir_all(&outside_sub).unwrap();
        assert_eq!(resolve_toplevel_by_walk(&outside_sub), None);
        let error = open_repo(&json!({ "path": outside_sub.display().to_string() })).unwrap_err();
        assert_eq!(
            error,
            format!("Not a git repository: {}", outside_sub.display())
        );
        // Outside any repository an empty .git dir is rejected by git, so open_repo must report it.
        let outside_empty = outside_root.join("empty-marker");
        std::fs::create_dir_all(outside_empty.join(".git")).unwrap();
        assert_eq!(resolve_toplevel_by_walk(&outside_empty), None);
        let error = open_repo(&json!({ "path": outside_empty.display().to_string() })).unwrap_err();
        assert_eq!(
            error,
            format!("Not a git repository: {}", outside_empty.display())
        );
        let _ = std::fs::remove_dir_all(&outside_root);
    }
}

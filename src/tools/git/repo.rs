//! repo.rs
//! tools::git::repo
//!
//! git CLI runner, repository toplevel resolution, and shared git argument readers.
//!

use crate::core::config::{describe_nearby, ensure_path_allowed};
use crate::core::external::{ExternalTool, MAX_PIPE_BYTES, ToolOutput, run_external};
use serde_json::Value;
use std::path::{Path, PathBuf};

pub(super) const GIT_TIMEOUT_MS: u64 = 120_000;

// 1. git runner ---------------------------------------------------------------
// Run a git command. On success (exit 0) returns stdout; on failure returns an stderr-based error.
pub(super) fn run_git(cwd: &Path, args: &[String]) -> Result<String, String> {
    run_external(ExternalTool::Git, args, Some(cwd), Some(GIT_TIMEOUT_MS)).and_then(checked_stdout)
}
pub(super) fn checked_stdout(output: ToolOutput) -> Result<String, String> {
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
// Environment that git reads while it looks for a repository; any of it can change the answer.
const DISCOVERY_ENV: [&str; 8] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_TEST_ASSUME_DIFFERENT_OWNER",
];
// Render an existing path the way git prints it: real path, `/` separators, no verbatim prefix.
fn git_path_form(path: &Path) -> Option<PathBuf> {
    let real = std::fs::canonicalize(path).ok()?;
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
// 저장소 소유자 판정 (git safe.directory 검사와 동일 기준)
#[cfg(windows)]
mod file_owner {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr;

    type Handle = *mut c_void;
    const SE_FILE_OBJECT: i32 = 1;
    const OWNER_SECURITY_INFORMATION: u32 = 0x0000_0001;
    const TOKEN_USER: i32 = 1;
    const TOKEN_LINKED_TOKEN: i32 = 19;
    const WIN_BUILTIN_ADMINISTRATORS_SID: i32 = 26;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetNamedSecurityInfoW(
            name: *const u16,
            object_type: i32,
            information: u32,
            owner: *mut *mut c_void,
            group: *mut *mut c_void,
            dacl: *mut *mut c_void,
            sacl: *mut *mut c_void,
            descriptor: *mut *mut c_void,
        ) -> u32;
        fn GetTokenInformation(
            token: Handle,
            class: i32,
            info: *mut c_void,
            size: u32,
            needed: *mut u32,
        ) -> i32;
        fn EqualSid(first: *const c_void, second: *const c_void) -> i32;
        fn IsWellKnownSid(sid: *const c_void, kind: i32) -> i32;
        fn CheckTokenMembership(token: Handle, sid: *const c_void, is_member: *mut i32) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(memory: *mut c_void) -> *mut c_void;
        fn CloseHandle(handle: Handle) -> i32;
    }

    pub(super) fn is_current_user(path: &Path) -> bool {
        let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut owner = ptr::null_mut();
        let mut descriptor = ptr::null_mut();
        // SAFETY: NUL 종료 경로, owner는 descriptor 해제 전까지 유효
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return false;
        }
        // SAFETY: 성공한 조회의 owner SID, descriptor 1회 해제
        unsafe {
            let owned = !owner.is_null() && accepts(owner);
            LocalFree(descriptor);
            owned
        }
    }
    // 현재 사용자 SID, 또는 관리자 계정의 Administrators 그룹
    // SAFETY: owner는 유효 SID
    unsafe fn accepts(owner: *const c_void) -> bool {
        // GetCurrentProcessToken 의사 핸들 (닫기 불필요)
        let token = ptr::without_provenance_mut::<c_void>(-4isize as usize);
        // TOKEN_USER 와 최대 길이 SID (8바이트 정렬)
        let mut user = [0u64; 16];
        let mut needed = 0u32;
        // SAFETY: 크기를 알린 정렬 버퍼, 첫 필드는 버퍼 안의 SID 포인터
        unsafe {
            let read = GetTokenInformation(
                token,
                TOKEN_USER,
                user.as_mut_ptr().cast(),
                size_of_val(&user) as u32,
                &mut needed,
            );
            if read != 0 && EqualSid(owner, *user.as_ptr().cast::<*const c_void>()) != 0 {
                return true;
            }
            if IsWellKnownSid(owner, WIN_BUILTIN_ADMINISTRATORS_SID) == 0 {
                return false;
            }
            let mut is_member = 0;
            if CheckTokenMembership(ptr::null_mut(), owner, &mut is_member) != 0 && is_member != 0 {
                return true;
            }
            // 권한 상승 전 관리자 (UAC 연결 토큰)
            let mut linked: Handle = ptr::null_mut();
            let found = GetTokenInformation(
                token,
                TOKEN_LINKED_TOKEN,
                (&raw mut linked).cast(),
                size_of::<Handle>() as u32,
                &mut needed,
            );
            if found == 0 || linked.is_null() {
                return false;
            }
            let checked = CheckTokenMembership(linked, owner, &mut is_member);
            CloseHandle(linked);
            checked != 0 && is_member != 0
        }
    }
}
#[cfg(unix)]
mod file_owner {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    unsafe extern "C" {
        safe fn geteuid() -> u32;
    }
    pub(super) fn is_current_user(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.uid() == geteuid())
    }
}
// Whether git accepts git_dir as a repository whose work tree is toplevel; false also covers every shape this reader does not decide.
fn is_plain_repository(git_dir: &Path, toplevel: &Path) -> bool {
    // 1. HEAD: a branch reference or a detached object id
    let head_path = git_dir.join("HEAD");
    if !std::fs::symlink_metadata(&head_path).is_ok_and(|metadata| metadata.is_file()) {
        return false;
    }
    let Ok(head) = std::fs::read(&head_path) else {
        return false;
    };
    let detached = head.len() >= 40 && head[..40].iter().all(u8::is_ascii_hexdigit);
    if !detached && !head.starts_with(b"ref: refs/") {
        return false;
    }

    // 2. Shared directory of a linked worktree
    let commondir = match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => return false,
    };
    let shared = match &commondir {
        Some(text) if text.trim().is_empty() => return false,
        Some(text) => git_dir.join(text.trim_end_matches(['\r', '\n'])),
        None => git_dir.to_path_buf(),
    };
    // The trailing `.` needs search permission on Unix, which git demands too.
    if !shared.join("objects/.").is_dir() || !shared.join("refs/.").is_dir() {
        return false;
    }

    // 3. Repository config
    let config = match std::fs::read_to_string(shared.join("config")) {
        Ok(config) => config,
        Err(error) => return error.kind() == std::io::ErrorKind::NotFound,
    };
    let Some(settings) = core_settings(&config) else {
        return false;
    };
    settings.iter().all(|(key, value)| match key.as_str() {
        "repositoryformatversion" => matches!(*value, "0" | "1"),
        // git ignores both keys of the shared config in a linked worktree.
        "bare" => *value == "false" || (commondir.is_some() && *value == "true"),
        "worktree" => {
            commondir.is_some()
                || (!value.contains(['"', '\\', '#', ';'])
                    && git_path_form(&git_dir.join(value)).as_deref() == Some(toplevel))
        }
        _ => true,
    })
}
// Collect the `[core]` entries of a repository config; None for repository extensions and for any line git could reject or read differently.
fn core_settings(config: &str) -> Option<Vec<(String, &str)>> {
    let mut settings = Vec::new();
    let mut section = None;
    for line in config.lines().map(str::trim_ascii) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }

        // 1. Section header
        if let Some(header) = line.strip_prefix('[') {
            let header = header.strip_suffix(']')?;
            let (name, subsection) = match header.split_once([' ', '\t']) {
                Some((name, quoted)) => {
                    let inner = quoted.trim_ascii_start().strip_prefix('"')?;
                    (name, Some(inner.strip_suffix('"')?))
                }
                None => (header, None),
            };
            let named = !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'));
            let name = name.to_ascii_lowercase();
            if !named
                || subsection.is_some_and(|inner| inner.contains(['"', '\\']))
                || name.split('.').next() == Some("extensions")
            {
                return None;
            }
            section = Some(name == "core" && subsection.is_none());
            continue;
        }

        // 2. Entry
        let in_core = section?;
        let (key, value) = line.split_once('=')?;
        let key = key.trim_ascii_end();
        if !key.starts_with(|first: char| first.is_ascii_alphabetic())
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return None;
        }

        // 3. Value that ends on this line
        let mut quoted = false;
        let mut chars = value.chars();
        while let Some(next) = chars.next() {
            match next {
                '\\' => {
                    let escaped = chars.next()?;
                    if !matches!(escaped, 'n' | 't' | 'b' | '\\' | '"') {
                        return None;
                    }
                }
                '"' => quoted = !quoted,
                '#' | ';' if !quoted => break,
                _ => {}
            }
        }
        if quoted {
            return None;
        }
        if in_core {
            settings.push((key.to_ascii_lowercase(), value.trim_ascii()));
        }
    }
    Some(settings)
}
// Resolve the toplevel by walking ancestors for a .git marker; None means the caller falls back to the rev-parse spawn.
fn resolve_toplevel_by_walk(path: &Path) -> Option<PathBuf> {
    if DISCOVERY_ENV
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return None;
    }
    // git walks up from the real path of its cwd, not through links.
    let start = git_path_form(path)?;
    #[cfg(unix)]
    let start_device = {
        use std::os::unix::fs::MetadataExt;
        std::fs::metadata(&start).ok()?.dev()
    };
    for ancestor in start.ancestors() {
        // git stops at a filesystem boundary.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if std::fs::metadata(ancestor).ok()?.dev() != start_device {
                return None;
            }
        }
        // Bare repository or git-dir interior: spawn decides.
        if std::fs::symlink_metadata(ancestor.join("HEAD")).is_ok_and(|head| !head.is_dir()) {
            return None;
        }
        let marker = ancestor.join(".git");
        let marker_metadata = match std::fs::symlink_metadata(&marker) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let git_dir = if marker_metadata.is_dir() {
            marker.clone()
        } else if marker_metadata.is_file() {
            let gitfile = std::fs::read_to_string(&marker).ok()?;
            let target = gitfile
                .strip_prefix("gitdir: ")?
                .trim_end_matches(['\r', '\n']);
            if target.is_empty() {
                return None;
            }
            git_path_form(&ancestor.join(target))?
        } else {
            return None;
        };
        let accepted = is_plain_repository(&git_dir, ancestor)
            && [marker.as_path(), ancestor, git_dir.as_path()]
                .into_iter()
                .all(file_owner::is_current_user);
        return accepted.then(|| ancestor.to_path_buf());
    }
    None
}
pub(super) struct Repository {
    // Requested folder; git finds this repository from here.
    pub(super) folder: PathBuf,
    pub(super) worktree: PathBuf,
    // Git directory of a work tree that core.worktree or GIT_WORK_TREE puts elsewhere.
    // From inside such a tree git opens another repository, or none.
    pub(super) detached_git_dir: Option<String>,
    // Found by the walk: no discovery variables, no repository extensions.
    pub(super) is_plain: bool,
}
// Folder where a plain git command answers for the repository.
pub(super) fn open_repo(args: &Value) -> Result<PathBuf, String> {
    let repository = locate_repo(args)?;
    Ok(match repository.detached_git_dir {
        Some(_) => repository.folder,
        None => repository.worktree,
    })
}
pub(super) fn locate_repo(args: &Value) -> Result<Repository, String> {
    let path = resolve_repo_path(args)?;
    // 없는 경로 (기동 오류 구분)
    if !path.exists() {
        return Err(format!(
            "Path does not exist: {}{}",
            path.display(),
            describe_nearby(&path)
        ));
    }
    // 스폰 없는 조상 탐색으로 해석; 애매하면 아래 rev-parse 스폰으로 폴백한다.
    // 탐색은 git 스폰 1회보다 훨씬 싸서 매번 다시 한다 (캐시는 .git 교체·중첩 init을 놓침).
    if let Some(worktree) = resolve_toplevel_by_walk(&path) {
        return Ok(Repository {
            folder: path,
            worktree,
            detached_git_dir: None,
            is_plain: true,
        });
    }
    let locate = git_args(&["rev-parse", "--show-toplevel", "--absolute-git-dir"]);
    let located = match run_git(&path, &locate) {
        Ok(located) => located,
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
    let Some((toplevel, git_dir)) = located.trim().rsplit_once('\n') else {
        return Err(format!("Not a git repository: {}", path.display()));
    };
    let worktree = PathBuf::from(toplevel.trim_end());
    // core.worktree 등으로 떨어진 작업 트리 (그 안의 git은 다른 저장소를 연다)
    let leads_back = git_path_form(&path).as_deref() == Some(worktree.as_path())
        || run_git(&worktree, &locate).is_ok_and(|again| again.trim() == located.trim());
    if !leads_back {
        // The configured tree has to be a folder this server may read.
        ensure_path_allowed(toplevel.trim_end())?;
    }
    Ok(Repository {
        folder: path,
        worktree,
        detached_git_dir: (!leads_back).then(|| git_dir.to_string()),
        is_plain: false,
    })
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
    use super::super::{
        handle_amend_git_commit, handle_commit_git_staged, handle_show_git_diff,
        handle_show_git_revision, handle_show_git_status, handle_stage_git_changes,
    };
    use super::*;
    use crate::core::response::RawResult;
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
        let expected = format!("Path does not exist: {}", path.display());
        assert!(error.starts_with(&expected), "{error}");
        let nearest = format!("; nearest existing folder: {}", dir.display());
        assert!(error.contains(&nearest), "{error}");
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
    fn git(cwd: &Path, args: &[&str]) -> String {
        run_git(cwd, &git_args(args)).unwrap()
    }
    fn commit_file(repo: &Path) {
        std::fs::write(repo.join("file.txt"), "text\n").unwrap();
        git(repo, &["add", "."]);
        let identity = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        git(repo, &[&identity[..], &["commit", "-qm", "init"]].concat());
    }
    // Real git decides; the walk may only agree or abstain, and open_repo must end at the same verdict.
    fn assert_git_verdict(label: &str, path: &Path, walks: bool) -> Option<PathBuf> {
        let expected = run_git(path, &git_args(&["rev-parse", "--show-toplevel"]))
            .ok()
            .map(|toplevel| toplevel.trim().to_string());
        let shown = |found: PathBuf| found.to_string_lossy().into_owned();
        let walked = resolve_toplevel_by_walk(path).map(shown);
        assert_eq!(walked.is_some(), walks, "{label}: walked to {walked:?}");
        if walks {
            assert_eq!(walked, expected, "{label}: walk");
        }
        let opened = open_repo(&json!({ "path": path.display().to_string() }));
        assert_eq!(
            opened.clone().ok().map(shown),
            expected,
            "{label}: {opened:?}"
        );
        expected.map(PathBuf::from)
    }
    #[test]
    fn walk_matches_git_for_repository_layouts() {
        let root = walk_fixture_root("walklayouts");
        let repo = root.join("repo");
        let deep = repo.join("src").join("deep");
        std::fs::create_dir_all(&deep).unwrap();
        git(&root, &["init", "-q", "repo"]);
        assert_git_verdict("unborn branch", &deep, true);
        commit_file(&repo);
        assert_git_verdict("toplevel", &repo, true);
        assert_git_verdict("git dir", &repo.join(".git"), false);
        assert_git_verdict("git dir interior", &repo.join(".git/objects"), false);

        // 1. Linked worktree, also of a bare repository
        git(&repo, &["worktree", "add", "-q", "--detach", "../linked"]);
        assert_git_verdict("linked worktree", &root.join("linked"), true);
        git(&root, &["clone", "-q", "--bare", "repo", "bare.git"]);
        assert_git_verdict("bare", &root.join("bare.git"), false);
        assert_git_verdict("bare interior", &root.join("bare.git/refs"), false);
        let from_bare = ["worktree", "add", "-q", "--detach", "../bare-linked"];
        git(&root.join("bare.git"), &from_bare);
        assert_git_verdict("bare worktree", &root.join("bare-linked"), true);

        // 2. Submodule: git dir under the superproject, core.worktree pointing back
        let local = ["-c", "protocol.file.allow=always", "submodule", "add", "-q"];
        git(&repo, &[&local[..], &["../bare.git", "sub"]].concat());
        assert!(git(&repo.join("sub"), &["config", "core.worktree"]).contains("sub"));
        let submodule = assert_git_verdict("submodule", &repo.join("sub"), true).unwrap();
        assert!(submodule.ends_with("repo/sub"));
        assert_git_verdict("submodule git dir", &repo.join(".git/modules/sub"), false);

        // 3. Path that enters the repository through a link
        let link = root.join("link");
        #[cfg(windows)]
        let linked = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([&link, &deep])
            .output()
            .is_ok_and(|output| output.status.success());
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&deep, &link).is_ok();
        assert!(linked);
        let through = assert_git_verdict("link", &link, true).unwrap();
        assert!(through.ends_with("repo"));
        let _ = std::fs::remove_dir(&link).or_else(|_| std::fs::remove_file(&link));
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn walk_matches_git_for_marker_and_config_shapes() {
        let root = walk_fixture_root("walkshapes");
        git(&root, &["init", "-q"]);
        let head = "ref: refs/heads/main\n";
        let id = "0123456789abcdef0123456789abcdef01234567\n";
        let cases = [
            // 1. Shapes the walk decides
            ("missing-config", head, "", true),
            ("detached", id, "[core]\n\tbare = false\n", true),
            (
                "version-1",
                head,
                "[core]\nrepositoryformatversion = 1\n",
                true,
            ),
            ("own-worktree", head, "[core]\n\tworktree = ../\n", true),
            (
                "quoted-values",
                head,
                "# note\n[remote \"a b\"]\n\turl = \"C:\\\\x;y\" ; note\n[core]\n",
                true,
            ),
            ("subsection", head, "[core \"x\"]\n\tbare = true\n", true),
            // 2. Shapes that git rejects or reads differently
            ("bad-head", "garbage\n", "", false),
            ("bare-key", head, "[core]\n\tbare = true\n", false),
            ("bare-implicit", head, "[core]\n\tbare\n", false),
            ("bare-same-line", head, "[Core] Bare = true\n", false),
            ("bare-comment", head, "[core] bare = true # ]\n", false),
            (
                "version-99",
                head,
                "[core]\nrepositoryformatversion = 99\n",
                false,
            ),
            (
                "extension",
                head,
                "[core]\nrepositoryformatversion = 1\n[extensions]\n\tunknown = 1\n",
                false,
            ),
            (
                "extension-subsection",
                head,
                "[core]\nrepositoryformatversion = 1\n[extensions \"x\"]\n\ty = 1\n",
                false,
            ),
            ("malformed", head, "[core\n", false),
            ("bad-escape", head, "[user]\n\tname = a\\q\n", false),
            ("open-quote", head, "[user]\n\tname = \"a\n", false),
            ("continued", head, "[user]\n\tname = a\\\nbare = b\n", false),
        ];
        for (label, head, config, walks) in cases {
            let repo = root.join(label);
            std::fs::create_dir(&repo).unwrap();
            init_git_dir(&repo.join(".git"));
            std::fs::write(repo.join(".git/HEAD"), head).unwrap();
            if !config.is_empty() {
                std::fs::write(repo.join(".git/config"), config).unwrap();
            }
            assert_git_verdict(label, &repo, walks);
        }

        // 3. Gitfile text
        let target = root.join("missing-config/.git").display().to_string();
        for (label, text, walks) in [
            ("gitfile", format!("gitdir: {target}\r\n"), true),
            ("gitfile-no-space", format!("gitdir:{target}\n"), false),
            ("gitfile-empty", "gitdir: \n".to_string(), false),
        ] {
            let repo = root.join(label);
            std::fs::create_dir(&repo).unwrap();
            std::fs::write(repo.join(".git"), text).unwrap();
            assert_git_verdict(label, &repo, walks);
        }
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn worktree_config_extension_falls_back_to_git() {
        let dir = temp_repo("rust-fs-mcp-wtconfig");
        git(&dir, &["config", "extensions.worktreeConfig", "true"]);
        assert_git_verdict("extension only", &dir, false);
        git(&dir, &["config", "--worktree", "core.bare", "true"]);
        assert_git_verdict("bare by worktree config", &dir, false);
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn text_of(result: &RawResult) -> &str {
        assert!(!result.is_error, "{result:?}");
        result.content[0]["text"].as_str().unwrap()
    }
    #[test]
    fn detached_work_tree_is_read_but_not_written() {
        // git would open the enclosing repository from inside the configured work tree.
        let root = walk_fixture_root("walkexternal");
        git(&root, &["init", "-q"]);
        git(&root, &["init", "-q", "repo"]);
        std::fs::create_dir(root.join("tree")).unwrap();
        let repo = root.join("repo");
        for (worktree, toplevel) in [("../../tree", root.join("tree")), ("../..", root.clone())] {
            git(&repo, &["config", "core.worktree", worktree]);
            let shown = git(&repo, &["rev-parse", "--show-toplevel"]);
            assert_eq!(Path::new(shown.trim()), toplevel);
            assert_eq!(resolve_toplevel_by_walk(&repo), None);
            std::fs::write(toplevel.join("a.txt"), "one\n").unwrap();
            let args = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
            git(&repo, &["config", "core.autocrlf", "false"]);
            git(&repo, &["add", "--", ":/a.txt"]);
            git(
                &repo,
                &[&args[..], &["commit", "-qm", "test: tree", "--allow-empty"]].concat(),
            );
            std::fs::write(toplevel.join("a.txt"), "two\n").unwrap();

            // 1. Reads answer for this repository and its own work tree
            let path = repo.display().to_string();
            let status =
                handle_show_git_status(&json!({ "path": path, "includeUntracked": false }));
            assert!(text_of(&status).ends_with("\n M a.txt"), "{status:?}");
            assert_eq!(status.structured.as_ref().unwrap()["path"], path.as_str());
            for names in [json!([]), json!([toplevel.join("a.txt")])] {
                let diff = handle_show_git_diff(&json!({ "path": path, "paths": names }));
                assert!(text_of(&diff).contains("-one\n+two"), "{diff:?}");
                let structured = diff.structured.as_ref().unwrap();
                assert_eq!(structured["path"], path.as_str());
                assert_eq!(
                    Path::new(structured["workTree"].as_str().unwrap()),
                    toplevel
                );
            }
            let ranged = handle_show_git_diff(&json!({
                "path": path, "source": "HEAD", "paths": [toplevel.join("a.txt")], "nameOnly": true
            }));
            assert_eq!(text_of(&ranged), "a.txt");
            let show = handle_show_git_revision(&json!({ "path": path, "object": "HEAD:a.txt" }));
            assert_eq!(text_of(&show), "one");
            let show =
                handle_show_git_revision(&json!({ "path": path, "object": "HEAD", "stat": true }));
            assert!(text_of(&show).contains("test: tree"), "{show:?}");

            // 2. Writes stay refused
            let head = git(&repo, &["rev-parse", "HEAD"]);
            for refused in [
                handle_stage_git_changes(&json!({ "path": path })),
                handle_commit_git_staged(
                    &json!({ "path": path, "message": "test: no", "all": true }),
                ),
                handle_amend_git_commit(&json!({ "path": path, "message": "test: no" })),
            ] {
                assert!(refused.is_error, "{refused:?}");
                let error = refused.content[0]["text"].as_str().unwrap();
                assert!(error.contains("does not lead back to"), "{error}");
            }
            assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
        }
        let shown = handle_show_git_revision(&json!({
            "path": root.join("tree").display().to_string(), "object": "HEAD"
        }));
        assert!(shown.is_error, "{shown:?}");
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn open_repo_follows_marker_changes() {
        let root = walk_fixture_root("walkchanges");
        git(&root, &["init", "-q"]);
        git(&root, &["init", "-q", "repo"]);
        let repo = root.join("repo");
        let sub = repo.join("a").join("b");
        std::fs::create_dir_all(&sub).unwrap();
        assert_eq!(assert_git_verdict("first", &sub, true), Some(repo.clone()));

        // 1. Nearer repository created after the first call
        git(&repo.join("a"), &["init", "-q"]);
        let nearer = assert_git_verdict("nested init", &sub, true);
        assert_eq!(nearer, Some(repo.join("a")));
        std::fs::remove_dir_all(repo.join("a/.git")).unwrap();

        // 2. Marker replaced, emptied, and removed
        std::fs::rename(repo.join(".git"), repo.join("moved")).unwrap();
        assert_eq!(
            assert_git_verdict("removed", &sub, true),
            Some(root.clone())
        );
        std::fs::create_dir(repo.join(".git")).unwrap();
        assert_eq!(
            assert_git_verdict("emptied", &sub, false),
            Some(root.clone())
        );
        std::fs::remove_dir(repo.join(".git")).unwrap();
        std::fs::write(repo.join(".git"), "gitdir: moved\n").unwrap();
        assert_eq!(
            assert_git_verdict("gitfile", &sub, true),
            Some(repo.clone())
        );

        // 3. Config changed after the first call
        git(&repo, &["config", "core.bare", "true"]);
        assert_eq!(assert_git_verdict("made bare", &sub, false), None);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn foreign_owner_is_not_the_current_user() {
        let dir = walk_fixture_root("walkowner");
        assert!(file_owner::is_current_user(&dir));
        assert!(!file_owner::is_current_user(&dir.join("missing")));
        // TrustedInstaller on Windows
        #[cfg(windows)]
        assert!(!file_owner::is_current_user(&PathBuf::from(
            std::env::var_os("SystemRoot").unwrap()
        )));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn environment_and_process_use_match_git() {
        let root = walk_fixture_root("walkenv");
        git(&root, &["init", "-q"]);
        git(&root, &["init", "-q", "repo"]);
        let repo = root.join("repo");
        let sub = repo.join("sub");
        std::fs::create_dir(&sub).unwrap();
        let no_config = root.join("no-config");
        std::fs::write(&no_config, "").unwrap();
        let (outer_git, repo_git) = (root.join(".git"), repo.join(".git"));
        let empty = PathBuf::new();
        // Search path without git; the test binary still finds its runtime libraries.
        let search = std::env::var_os("PATH").unwrap();
        let without_git = std::env::split_paths(&search)
            .filter(|dir| !dir.join("git").exists() && !dir.join("git.exe").exists());
        let no_git = PathBuf::from(std::env::join_paths(without_git).unwrap());
        let cases: [(&str, &[(&str, &Path)]); 10] = [
            ("walks", &[]),
            ("no-spawn", &[("PATH", &no_git)]),
            ("falls-back", &[("GIT_DIR", &repo_git)]),
            ("falls-back", &[("GIT_WORK_TREE", &repo)]),
            ("falls-back", &[("GIT_COMMON_DIR", &outer_git)]),
            ("falls-back", &[("GIT_OBJECT_DIRECTORY", &no_config)]),
            ("falls-back", &[("GIT_OBJECT_DIRECTORY", &empty)]),
            ("falls-back", &[("GIT_CEILING_DIRECTORIES", &repo)]),
            (
                "falls-back",
                &[("GIT_DISCOVERY_ACROSS_FILESYSTEM", Path::new("1"))],
            ),
            (
                "falls-back",
                &[
                    ("GIT_TEST_ASSUME_DIFFERENT_OWNER", Path::new("1")),
                    ("GIT_CONFIG_GLOBAL", &no_config),
                ],
            ),
        ];
        for (expect, vars) in cases {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tools::git::repo::tests::environment_child_run",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("RFM_GIT_CHILD_PATH", &sub)
                .env("RFM_GIT_CHILD_EXPECT", expect)
                .envs(vars.iter().copied())
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{expect} with {vars:?}:\n{stdout}\n{stderr}"
            );
        }
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    #[ignore = "child process of environment_and_process_use_match_git"]
    fn environment_child_run() {
        let path = PathBuf::from(std::env::var_os("RFM_GIT_CHILD_PATH").unwrap());
        let expect = std::env::var("RFM_GIT_CHILD_EXPECT").unwrap();
        if expect != "no-spawn" {
            assert_git_verdict(&expect, &path, expect == "walks");
            return;
        }
        // An ordinary repository opens although no git program can start.
        let error = run_git(&path, &git_args(&["--version"])).unwrap_err();
        assert!(error.contains("git was not found"), "{error}");
        let opened = open_repo(&json!({ "path": path.display().to_string() })).unwrap();
        assert_eq!(opened, path.parent().unwrap());
    }
}

//! snapshot.rs
//! tools::git::snapshot
//!
//! Repository state read from the git folder without a git run: the index listing and the commit that HEAD names.
//! None stands for every shape these readers do not decide; the caller then asks git.
//! They answer only for a repository the ancestor walk resolved, whose config has no extensions (SHA-1 ids, files as refs).
//!

use crate::core::process::tree::GitFolders;
use std::io::ErrorKind;
use std::path::Path;

const HASH_LEN: usize = 20;
const HEX: &[u8; 16] = b"0123456789abcdef";

// `ls-files -s -z` 와 같은 글
pub(super) fn read_index(worktree: &Path) -> Option<String> {
    if std::env::var_os("GIT_INDEX_FILE").is_some() {
        return None;
    }
    match std::fs::read(GitFolders::locate(worktree).git_dir.join("index")) {
        Ok(index) => list_index(&index),
        // 첫 git add 전
        Err(error) => (error.kind() == ErrorKind::NotFound).then(String::new),
    }
}
fn list_index(index: &[u8]) -> Option<String> {
    let word = |at: usize| {
        let bytes = index.get(at..at + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes))
    };

    // 1. 머리글 (이름을 압축한 4판 제외)
    if !index.starts_with(b"DIRC") || !matches!(word(4)?, 2 | 3) {
        return None;
    }
    let body = index.get(..index.len().checked_sub(HASH_LEN)?)?;

    // 2. 항목 (8바이트 단위, NUL 채움)
    let mut listing = String::with_capacity(body.len());
    let mut at = 12;
    for _ in 0..word(8)? {
        let mode = word(at + 24)?;
        let oid = body.get(at + 40..at + 60)?;
        let flags = *body.get(at + 60)?;
        let name_at = at + if flags & 0x40 == 0 { 62 } else { 64 };
        let name = body.get(name_at..)?.split(|byte| *byte == 0).next()?;
        listing.push_str(&format!("{mode:06o} "));
        for byte in oid {
            listing.push(char::from(HEX[usize::from(byte >> 4)]));
            listing.push(char::from(HEX[usize::from(byte & 15)]));
        }
        listing.push_str(&format!(" {}\t", (flags >> 4) & 3));
        listing.push_str(std::str::from_utf8(name).ok()?);
        listing.push('\0');
        at += (name_at - at + name.len() + 8) & !7;
    }

    // 3. 확장 (소문자는 항목의 뜻을 바꾸는 나눈·희소 인덱스)
    while at < body.len() {
        if !body.get(at)?.is_ascii_uppercase() {
            return None;
        }
        at += 8 + word(at + 4)? as usize;
    }
    (at == body.len()).then_some(listing)
}
pub(super) fn read_head(worktree: &Path) -> Option<String> {
    let folders = GitFolders::locate(worktree);
    let head = std::fs::read_to_string(folders.git_dir.join("HEAD")).ok()?;
    let recorded = match head.trim_end().strip_prefix("ref: ") {
        Some(name) if name.starts_with("refs/heads/") => {
            std::fs::read_to_string(folders.common_dir.join(name)).ok()?
        }
        Some(_) => return None,
        None => head,
    };
    let oid = recorded.trim_end();
    let is_oid = oid.len() == HASH_LEN * 2 && oid.bytes().all(|byte| byte.is_ascii_hexdigit());
    is_oid.then(|| oid.to_string())
}
// `[branch abbrev] subject` 줄이 HEAD 의 커밋과 맞을 때만
pub(super) fn read_landed(worktree: &Path, printed: &str) -> Option<(String, String)> {
    let oid = read_head(worktree)?;
    let subject = printed
        .lines()
        .filter(|line| line.starts_with('['))
        .find_map(|line| {
            line.match_indices("] ").find_map(|(at, _)| {
                let abbrev = line[..at].rsplit(' ').next()?;
                let is_head = abbrev.len() >= 4 && oid.starts_with(abbrev);
                is_head.then(|| line[at + 2..].trim().to_string())
            })
        })?;
    Some((oid, subject))
}
#[cfg(test)]
mod tests {
    use super::super::repo::{git_args, run_git};
    use super::super::scope::temp_repo_with_subfolder;
    use super::*;

    #[test]
    fn the_index_reads_as_git_lists_it() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-snapshot-index");
        let git = |args: &[&str]| run_git(&dir, &git_args(args)).unwrap();
        let assert_listed = |label: &str| {
            let listed = git(&["ls-files", "-s", "-z"]);
            assert_eq!(read_index(&dir).as_deref(), Some(&*listed), "{label}");
        };
        // 1. 이름 길이별 채움, 한글, 실행 권한
        for length in 1..=9 {
            std::fs::write(dir.join("x".repeat(length)), "x").unwrap();
        }
        std::fs::write(dir.join("한글 이름.txt"), "x").unwrap();
        git(&["add", "."]);
        git(&["update-index", "--chmod=+x", "xx"]);
        assert_listed("names");

        // 2. 추적만 시작한 항목 (3판)
        std::fs::write(dir.join("later.txt"), "x").unwrap();
        git(&["add", "-N", "later.txt"]);
        assert_eq!(std::fs::read(dir.join(".git/index")).unwrap()[7], 3);
        assert_listed("intent to add");
        git(&["rm", "-q", "--cached", "later.txt"]);

        // 3. 충돌한 이름의 단계
        git(&["commit", "-qm", "test: names"]);
        git(&["checkout", "-qb", "side"]);
        for (branch, text) in [("side", "side\n"), ("-", "main\n")] {
            if branch == "-" {
                git(&["checkout", "-q", "-"]);
            }
            std::fs::write(dir.join("base.txt"), text).unwrap();
            git(&["commit", "-qam", "test: edit"]);
        }
        assert!(run_git(&dir, &git_args(&["merge", "side"])).is_err());
        assert_eq!(git(&["ls-files", "-u"]).lines().count(), 3);
        assert_listed("conflict");
        git(&["merge", "--abort"]);

        // 4. git 에 맡기는 형식
        for (label, args) in [
            ("version 4", &["update-index", "--index-version", "4"][..]),
            ("split", &["update-index", "--split-index"]),
        ] {
            git(args);
            assert_eq!(read_index(&dir), None, "{label}");
            git(&["update-index", "--no-split-index", "--index-version", "2"]);
            assert_listed(label);
        }
        let whole = std::fs::read(dir.join(".git/index")).unwrap();
        for cut in [0, 11, 40, whole.len() / 2, whole.len() - 1] {
            assert_eq!(list_index(&whole[..cut]), None, "{cut}");
        }
        std::fs::remove_file(dir.join(".git/index")).unwrap();
        assert_listed("no index");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn a_landed_commit_is_read_only_when_head_agrees() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-snapshot-head");
        let git = |args: &[&str]| run_git(&dir, &git_args(args)).unwrap();
        let commit = |subject: &str| git(&["commit", "--allow-empty", "-m", subject]);
        let head = || git(&["rev-parse", "HEAD"]).trim().to_string();

        // 1. 브랜치 이름과 제목의 괄호, 떨어진 HEAD
        git(&["checkout", "-qb", "a]b"]);
        let printed = commit("test: [x] 한글] 제목");
        let landed = (head(), "test: [x] 한글] 제목".to_string());
        assert_eq!(read_landed(&dir, &printed), Some(landed));
        git(&["checkout", "-q", "--detach"]);
        let detached = commit("test: detached");
        let landed = (head(), "test: detached".to_string());
        assert_eq!(read_landed(&dir, &detached), Some(landed));

        // 2. 다른 커밋을 가리키는 HEAD, 묶인 참조
        assert_eq!(read_landed(&dir, &printed), None);
        git(&["checkout", "-q", "a]b"]);
        assert_eq!(read_head(&dir), Some(head()));
        git(&["pack-refs", "--all"]);
        assert_eq!(read_head(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

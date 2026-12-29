//! worktree.rs
//! tools::git::worktree
//!
//! show-git-status and stage-git-changes handlers over the working tree and index.
//!

use super::repo::{git_args, open_repo, run_git, string_array};
use super::scope::{failure_text, open_scope};
use crate::core::process::tree::ChangeKind;
use crate::core::response::RawResult;
use crate::tools::args::common::bool_field;
use serde_json::{Value, json};
use std::path::Path;

// 1. Status and index tools ---------------------------------------------------
pub fn handle_show_git_status(args: &Value) -> RawResult {
    let worktree = match open_repo(args) {
        Ok(worktree) => worktree,
        Err(error) => return RawResult::error(error),
    };

    // The porcelain body ships in text once; the previous structured.status copy plus the
    // structured.entries line array sent the same output three times in one envelope.
    match status_text(&worktree, bool_field(args, "includeUntracked", true)) {
        Ok(status) => {
            RawResult::structured(status, json!({ "path": worktree.display().to_string() }))
        }
        Err(error) => RawResult::error(error),
    }
}
fn status_text(worktree: &Path, include_untracked: bool) -> Result<String, String> {
    let mut parts = vec!["status", "--porcelain", "--branch"];
    if !include_untracked {
        parts.push("--untracked-files=no");
    }
    let output = run_git(worktree, &git_args(&parts))?;
    Ok(output.trim_end().to_string())
}
// Stage the named paths, or everything under the requested path when none are named.
pub fn handle_stage_git_changes(args: &Value) -> RawResult {
    // 빈 목록이 전체 대상으로 넓어지지 않게 거절
    if args.get("paths") == Some(&json!([])) {
        return RawResult::error(
            "paths is empty, so nothing was staged; name the files, or leave paths out to take every change below path",
        );
    }
    let scope = match open_scope(args) {
        Ok(scope) => scope,
        Err(error) => return RawResult::error(error),
    };
    let names = string_array(args, "paths").unwrap_or_default();
    let specs = if names.is_empty() {
        Ok(vec![scope.own_spec.clone()])
    } else {
        scope.resolve_names(&names, &[])
    };
    let specs = match specs {
        Ok(specs) => specs,
        Err(error) => return RawResult::error(error),
    };

    // --verbose 는 바뀐 파일마다 한 줄
    let mut command = git_args(&["add", "--verbose"]);
    for flag in ["all", "update", "force"] {
        if bool_field(args, flag, false) {
            command.push(format!("--{flag}"));
        }
    }
    let output = match scope.run_on_names(command, &specs, Some(ChangeKind::Index)) {
        Ok(output) => output,
        Err(error) => return RawResult::error(error),
    };
    let staged = output
        .stdout
        .lines()
        .filter(|line| line.starts_with("add '") || line.starts_with("remove '"))
        .count();
    if let Some(error) = failure_text(&output) {
        // 종료 코드 1은 나머지 파일을 이미 staged
        let kept = if output.status_code == Some(1) && staged > 0 {
            format!("\nFiles staged before this error: {staged}")
        } else {
            String::new()
        };
        return RawResult::error(format!("{error}{kept}"));
    }
    let mut summary = format!("Files staged: {staged}");
    if names.is_empty() {
        let path = args.get("path").and_then(Value::as_str).unwrap_or_default();
        summary.push_str(&format!(" (paths not given, so all changes under {path})"));
    }
    RawResult::structured(
        summary,
        json!({
            "path": scope.worktree.display().to_string(),
            "entries": specs.len(),
            "staged": staged
        }),
    )
}
#[cfg(test)]
mod tests {
    use super::super::repo::temp_repo;
    use super::super::scope::temp_repo_with_subfolder;
    use super::*;

    fn staged_names(dir: &Path) -> Vec<String> {
        run_git(dir, &git_args(&["diff", "--staged", "--name-only"]))
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }
    #[test]
    fn git_status_prints_non_ascii_paths_unquoted() {
        // 명령행 quotepath 우선
        let dir = temp_repo("rust-fs-mcp-quotepath");
        run_git(&dir, &git_args(&["config", "core.quotepath", "true"])).unwrap();
        std::fs::write(dir.join("한글파일.txt"), "x").unwrap();
        let status = handle_show_git_status(&json!({ "path": dir.display().to_string() }));
        assert!(!status.is_error, "{status:?}");
        let text = status.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("한글파일.txt"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_status_requires_path() {
        let result = handle_show_git_status(&json!({}));
        assert!(result.is_error, "{result:?}");
        assert_eq!(result.content[0]["text"], "Error: path is required");
    }
    #[test]
    fn git_add_reads_names_from_the_requested_folder() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-sub");
        for name in ["base.txt", "both.txt", "s/both.txt", "s/a.txt"] {
            std::fs::write(dir.join(name), "two\n").unwrap();
        }
        let sub = dir.join("s").display().to_string();
        let refused =
            handle_stage_git_changes(&json!({ "path": sub, "paths": ["a.txt", "base.txt"] }));
        assert!(refused.is_error, "{refused:?}");
        assert!(staged_names(&dir).is_empty());
        let added = handle_stage_git_changes(&json!({ "path": sub, "paths": ["both.txt"] }));
        assert!(!added.is_error, "{added:?}");
        assert_eq!(staged_names(&dir), ["s/both.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_add_takes_an_existing_name_literally() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-literal");
        for name in ["i.tsx", "[id].tsx"] {
            std::fs::write(dir.join(name), "x\n").unwrap();
        }
        let root = dir.display().to_string();
        let added = handle_stage_git_changes(&json!({ "path": root, "paths": ["[id].tsx"] }));
        assert!(!added.is_error, "{added:?}");
        assert_eq!(staged_names(&dir), ["[id].tsx"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_add_without_names_stages_everything_and_counts_it() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-all");
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        std::fs::write(dir.join("new.txt"), "x\n").unwrap();
        std::fs::remove_file(dir.join("s/a.txt")).unwrap();
        let args = json!({ "path": dir.display().to_string() });
        for expected in [3, 0] {
            let added = handle_stage_git_changes(&args);
            assert!(!added.is_error, "{added:?}");
            let text = added.content[0]["text"].as_str().unwrap_or_default();
            assert!(
                text.starts_with(&format!("Files staged: {expected} ")),
                "{text}"
            );
            assert_eq!(added.structured.unwrap()["staged"], expected);
        }

        // 파일 경로 하나
        std::fs::write(dir.join("base.txt"), "three\n").unwrap();
        std::fs::write(dir.join("both.txt"), "three\n").unwrap();
        let file = dir.join("both.txt").display().to_string();
        let added = handle_stage_git_changes(&json!({ "path": file }));
        assert_eq!(added.structured.unwrap()["staged"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_add_with_an_empty_list_stages_nothing() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-empty");
        std::fs::write(dir.join("new.txt"), "new").unwrap();
        let root = dir.display().to_string();
        for extra in [json!({}), json!({ "all": true })] {
            let mut args = json!({ "path": root, "paths": [] });
            args.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let refused = handle_stage_git_changes(&args);
            assert!(refused.is_error, "{refused:?}");
            let text = refused.content[0]["text"].as_str().unwrap();
            assert!(text.contains("paths is empty"), "{text}");
            assert!(staged_names(&dir).is_empty());
        }
        let whole = handle_stage_git_changes(&json!({ "path": root }));
        assert_eq!(whole.structured.unwrap()["staged"], 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_add_reports_what_was_staged_beside_an_ignored_name() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-ignored");
        for (name, text) in [(".gitignore", "*.log\n"), ("x.log", "x"), ("z.txt", "z")] {
            std::fs::write(dir.join(name), text).unwrap();
        }
        let root = dir.display().to_string();
        let added = handle_stage_git_changes(&json!({ "path": root, "paths": ["x.log", "z.txt"] }));
        assert!(added.is_error, "{added:?}");
        let text = added.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("x.log"), "{text}");
        assert!(text.contains("Files staged before this error: 1"), "{text}");
        // 도구에 없는 -f 대신 인자 이름
        assert!(text.contains("force: true"), "{text}");
        assert!(!text.contains("Use -f"), "{text}");
        assert!(!text.contains("git config"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn calls_at_the_same_time_all_stage_their_file() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-parallel");
        let root = dir.display().to_string();
        let names: Vec<String> = (0..8).map(|index| format!("p{index}.txt")).collect();
        for name in &names {
            std::fs::write(dir.join(name), "x\n").unwrap();
        }
        std::thread::scope(|threads| {
            for name in &names {
                let args = json!({ "path": root, "paths": [name] });
                threads.spawn(move || {
                    let added = handle_stage_git_changes(&args);
                    assert!(!added.is_error, "{added:?}");
                });
            }
        });
        assert_eq!(staged_names(&dir), names);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_add_takes_more_names_than_a_command_line() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-add-many");
        let names: Vec<String> = (0..1500)
            .map(|index| format!("generated-file-with-a-long-name-{index:05}.txt"))
            .collect();
        for name in &names {
            std::fs::write(dir.join("s").join(name), "x").unwrap();
        }
        let sub = dir.join("s").display().to_string();
        let added = handle_stage_git_changes(&json!({ "path": sub, "paths": names }));
        assert!(!added.is_error, "{added:?}");
        assert_eq!(added.structured.unwrap()["staged"], 1500);
        assert_eq!(staged_names(&dir).len(), 1500);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

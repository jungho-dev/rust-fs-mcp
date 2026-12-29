//! inspect.rs
//! tools::git::inspect
//!
//! Read-only history handlers: show-git-diff (patch / name-only / stat / check) and multi-revision show-git-revision.
//! Option-like revisions are rejected before git sees them, and path names are read from the requested folder.
//!

use super::content::{run_git_objects, run_git_patch};
use super::repo::{checked_stdout, run_git, string_array};
use super::scope::{GitScope, check_argv_names, failure_text, open_read_scope};
use crate::core::response::RawResult;
use crate::tools::args::common::bool_field;
use serde_json::{Value, json};

// 설정(color.ui, diff.external, textconv)과 무관한 원본 diff
const PLAIN_DIFF: [&str; 3] = ["--no-color", "--no-ext-diff", "--no-textconv"];

// 1. Diff tool ----------------------------------------------------------------
pub fn handle_show_git_diff(args: &Value) -> RawResult {
    // 선행 '-' 값은 git이 옵션(--output 등)으로 해석해 샌드박스 밖 임의 파일에 쓸 수 있어 거부.
    let source = args.get("source").and_then(Value::as_str);
    let target = args.get("target").and_then(Value::as_str);
    for value in [source, target].into_iter().flatten() {
        if value.starts_with('-') {
            return RawResult::error(format!("revision must not start with '-': {value}"));
        }
    }
    // 비교 범위 (staged 는 인덱스와 리비전 하나)
    let staged = bool_field(args, "staged", false);
    let mut range: Vec<String> = Vec::new();
    if staged {
        range.push("--staged".to_string());
    }
    range.extend([source, target].into_iter().flatten().map(str::to_string));
    if staged && (range.len() > 2 || range.iter().any(|revision| revision.contains(".."))) {
        return RawResult::error(
            "staged compares the index with one revision: pass one of source or target without a range, or drop staged to compare two revisions",
        );
    }
    let scope = match open_read_scope(args) {
        Ok(scope) => scope,
        Err(error) => return RawResult::error(error),
    };
    let names = string_array(args, "paths").unwrap_or_default();
    let specs = scope
        .resolve_names(&names, &range)
        .and_then(|specs| check_argv_names(&specs).map(|()| specs));
    let specs = match specs {
        Ok(specs) => specs,
        Err(error) => return RawResult::error(error),
    };

    let check = bool_field(args, "check", false);

    // 하위 폴더 실행에도 저장소 전체와 루트 기준 이름
    let mut command = scope.command(&["-c", "diff.relative=false", "diff"]);
    command.extend(PLAIN_DIFF.map(str::to_string));
    if check {
        // --check inspects the diff for whitespace errors and leftover conflict markers
        // instead of emitting a patch, so it supersedes the --name-only / --stat / --unified
        // output shapes; source/target/staged/paths still select which diff is inspected.
        command.push("--check".to_string());
    } else if bool_field(args, "nameOnly", false) {
        command.push("--name-only".to_string());
    } else if bool_field(args, "stat", false) {
        command.push("--stat".to_string());
    } else if let Some(context) = args.get("contextLines").and_then(Value::as_u64) {
        command.push(format!("--unified={context}"));
    }
    command.extend(range);
    // 경로 없이도 구분자 (리비전 오타의 경로 해석 방지)
    command.push("--".to_string());
    command.extend(specs);
    if check {
        return run_diff_check(&scope, &command);
    }
    let output = run_git_patch(&scope.folder, &command);
    let output = match output.and_then(checked_stdout) {
        Ok(output) => output.trim_end().to_string(),
        Err(error) => return RawResult::error(error),
    };

    // The diff body ships in text once instead of doubling as structured.diff.
    RawResult::structured(output, scope.location())
}
// `git diff --check` lists whitespace errors and leftover conflict markers, exiting with
// status 2 when any are found. That non-zero exit is a successful check result, not a git
// failure, so it is surfaced as clean=false with the offending lines; a genuine git error
// (bad revision, exit 128) still propagates as an error.
fn run_diff_check(scope: &GitScope, command: &[String]) -> RawResult {
    let output = match run_git_patch(&scope.folder, command) {
        Ok(output) => output,
        Err(error) => return RawResult::error(error),
    };
    let (text, clean) = match output.status_code {
        Some(0) => ("No whitespace errors or conflict markers", true),
        Some(code) if code > 0 && code < 128 => (output.stdout.trim_end(), false),
        _ => return RawResult::error(failure_text(&output).unwrap_or_default()),
    };
    let mut structured = scope.location();
    structured["clean"] = json!(clean);
    RawResult::structured(text.to_string(), structured)
}
// 2. Show tool ----------------------------------------------------------------
pub fn handle_show_git_revision(args: &Value) -> RawResult {
    let mut objects = string_array(args, "objects").unwrap_or_default();
    let from_single = objects.is_empty();
    if from_single && let Some(object) = args.get("object").and_then(Value::as_str) {
        objects.push(object.to_string());
    }
    // git 과 같은 기본값
    if objects.is_empty() {
        objects.push("HEAD".to_string());
    }
    // object 문자열에 섞여 온 " --stat" 플래그는 stat 필드로 승격하고 rev만 남긴다.
    // `rev:path`, `:/text`, `@{date}`, `^{/text}` 의 공백은 이름의 일부다.
    let mut stat_flag = bool_field(args, "stat", false);
    for object in objects.iter_mut() {
        if !object.trim().contains(char::is_whitespace) {
            continue;
        }
        let mut name = object.trim();
        while let Some(rest) = name.strip_suffix("--stat")
            && rest.ends_with(char::is_whitespace)
        {
            stat_flag = true;
            name = rest.trim_end();
        }
        let mut parts = name.split_whitespace();
        let takes_spaces = parts.next().is_some_and(|head| head.contains([':', '{']));
        if let Some(extra) = parts.find(|part| !takes_spaces || part.starts_with("--")) {
            return RawResult::error(format!(
                "unsupported token '{extra}' in object '{object}'; pass options via schema fields (stat, format, filePath)"
            ));
        }
        *object = name.to_string();
    }
    // 선행 '-' object는 git이 옵션(--output 등)으로 해석해 임의 파일 쓰기가 되므로 거부.
    for object in &objects {
        if object.starts_with('-') {
            return RawResult::error(format!("object must not start with '-': {object}"));
        }
    }
    let scope = match open_read_scope(args) {
        Ok(scope) => scope,
        Err(error) => return RawResult::error(error),
    };

    // Every requested revision goes to one git invocation, so a multi-revision history query
    // costs a single tool round-trip; stat / format=raw control the body instead of always
    // returning the full patch. filePath pairs with each revision as object:filePath.
    let mut command = scope.command(&["-c", "diff.relative=false", "show"]);
    command.extend(PLAIN_DIFF.map(str::to_string));
    command.push("--no-show-signature".to_string());
    if stat_flag {
        command.push("--stat".to_string());
    }
    if args.get("format").and_then(Value::as_str) == Some("raw") {
        command.push("--format=raw".to_string());
    }
    // Windows 구분자 정규화 (git 객체 경로는 `/`)
    let file_path = args
        .get("filePath")
        .and_then(Value::as_str)
        .map(|file| file.replace(std::path::MAIN_SEPARATOR, "/"));
    let mut named = Vec::with_capacity(objects.len());
    for object in &objects {
        let name = match &file_path {
            // object가 이미 rev:path 형태면 filePath를 중복 결합하지 않는다.
            Some(file) if !object.contains(':') => format!("{object}:./{file}"),
            _ => object.clone(),
        };
        named.push(name);
    }
    let batch_check = scope.command(&["cat-file", "--batch-check=%(objecttype) %(objectsize)"]);
    let output = run_git_objects(&scope.folder, &command, &batch_check, &named);
    let output = match output.and_then(checked_stdout) {
        Ok(output) => output.trim_end().to_string(),
        Err(error) => {
            // 루트 기준 filePath 판별
            let is_at_root = !scope.is_root()
                && file_path.as_deref().is_some_and(|file| {
                    objects.iter().any(|object| {
                        let named = format!("{object}:{file}");
                        run_git(&scope.worktree, &scope.command(&["cat-file", "-e", &named]))
                            .is_ok()
                    })
                });
            let Some(file) = file_path.filter(|_| is_at_root) else {
                return RawResult::error(error);
            };
            let here = scope.root_name(&file).unwrap_or_default();
            return RawResult::error(scope.misplaced_error(&[format!(
                "'{file}' ({here} is not in the revision, {file} is)"
            )]));
        }
    };

    // The show body ships in text once instead of doubling as structured.output.
    let mut structured = scope.location();
    if from_single {
        structured["object"] = json!(objects[0]);
    } else {
        structured["objects"] = json!(objects);
    }
    RawResult::structured(output, structured)
}
#[cfg(test)]
mod tests {
    use super::super::handle_commit_git_staged;
    use super::super::repo::{git_args, temp_repo};
    use super::super::scope::temp_repo_with_subfolder;
    use super::*;
    use crate::core::encoding::encode_text;
    use encoding_rs::EUC_KR;
    use std::path::Path;

    fn text_of(result: &RawResult) -> &str {
        result.content[0]["text"].as_str().unwrap_or_default()
    }
    #[test]
    fn git_diff_rejects_option_like_revision() {
        let result = handle_show_git_diff(&json!({ "source": "--output=escape" }));
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or("");
        assert!(text.contains("must not start with '-'"), "{text}");
    }
    #[test]
    fn git_show_absorbs_stat_token_from_object() {
        let dir = temp_repo("rust-fs-mcp-show-stat");
        let commit = handle_commit_git_staged(&json!({
            "path": dir.display().to_string(),
            "message": "test: create show fixture",
            "allowEmpty": true
        }));
        assert!(!commit.is_error, "{commit:?}");
        let result = handle_show_git_revision(
            &json!({ "path": dir.display().to_string(), "object": "HEAD --stat" }),
        );
        assert!(!result.is_error, "{result:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_show_rejects_unknown_token_in_object() {
        let result = handle_show_git_revision(&json!({ "object": "HEAD --patch" }));
        assert!(result.is_error, "{result:?}");
    }
    #[test]
    fn git_show_keeps_the_spaces_of_an_object_name() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-show-spaces");
        let root = dir.display().to_string();
        std::fs::write(dir.join("새  문서 - 1.txt"), "body\n").unwrap();
        run_git(&dir, &git_args(&["add", "."])).unwrap();
        run_git(&dir, &git_args(&["commit", "-qm", "test: spaced subject"])).unwrap();
        for (object, part) in [
            ("HEAD:새  문서 - 1.txt", "body"),
            (":/test: spaced", "test: spaced subject"),
            ("HEAD^{/spaced subject} --stat", "1 file changed"),
        ] {
            let shown = handle_show_git_revision(&json!({ "path": root, "object": object }));
            assert!(!shown.is_error, "{shown:?}");
            assert!(text_of(&shown).contains(part), "{object}: {shown:?}");
        }
        for object in ["HEAD:base.txt --patch", "HEAD HEAD~1"] {
            let refused = handle_show_git_revision(&json!({ "path": root, "object": object }));
            assert!(text_of(&refused).contains("unsupported token"), "{object}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_show_rejects_option_like_object() {
        let result = handle_show_git_revision(&json!({ "object": "--output=escape" }));
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or("");
        assert!(text.contains("must not start with '-'"), "{text}");
    }
    #[test]
    fn git_diff_reads_names_from_the_requested_folder() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-sub");
        run_git(&dir, &git_args(&["config", "diff.relative", "true"])).unwrap();
        for name in ["base.txt", "both.txt", "s/both.txt", "s/a.txt"] {
            std::fs::write(dir.join(name), "two \n").unwrap();
        }
        let sub = dir.join("s").display().to_string();
        let named = |names: &[&str]| {
            handle_show_git_diff(&json!({ "path": sub, "paths": names, "nameOnly": true }))
        };
        assert_eq!(text_of(&named(&["a.txt"])), "s/a.txt");
        assert_eq!(text_of(&named(&["both.txt"])), "s/both.txt");
        assert_eq!(text_of(&named(&["../both.txt"])), "both.txt");
        let refused = named(&["base.txt"]);
        assert!(refused.is_error, "{refused:?}");

        // 이름 없는 호출은 저장소 전체
        assert_eq!(text_of(&named(&[])).lines().count(), 4);
        let check =
            handle_show_git_diff(&json!({ "path": sub, "paths": ["a.txt"], "check": true }));
        assert_eq!(check.structured.as_ref().unwrap()["clean"], false);
        assert!(text_of(&check).contains("s/a.txt"), "{check:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_text_is_right_for_utf8_and_euc_kr_files() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-encoding");
        let root = dir.display().to_string();
        let legacy = |text: &str| encode_text(text, EUC_KR, false).unwrap().into_owned();
        std::fs::write(dir.join("옛글.txt"), legacy("가나다\r\n처\r\n")).unwrap();
        std::fs::write(dir.join("새글.txt"), "가나다\n").unwrap();
        run_git(&dir, &git_args(&["add", "."])).unwrap();
        run_git(&dir, &git_args(&["commit", "-m", "feat: 한글 추가"])).unwrap();
        std::fs::write(dir.join("옛글.txt"), legacy("가나다\r\n천 \r\n")).unwrap();
        std::fs::write(dir.join("새글.txt"), "라마바\n").unwrap();

        let diff = handle_show_git_diff(&json!({ "path": root }));
        for part in [
            "b/옛글.txt",
            " 가나다\r\n-처\r\n+천",
            "b/새글.txt",
            "-가나다\n+라마바",
        ] {
            assert!(text_of(&diff).contains(part), "{part}: {diff:?}");
        }
        std::fs::write(dir.join("옛글.txt"), legacy("가나다 \r\n처\r\n")).unwrap();
        let check = handle_show_git_diff(&json!({ "path": root, "check": true }));
        assert!(text_of(&check).contains("+가나다"), "{check:?}");

        let show = handle_show_git_revision(&json!({ "path": root, "object": "HEAD" }));
        for part in [
            "feat: 한글 추가",
            "b/옛글.txt",
            "+가나다\r\n+처",
            "+가나다\n",
        ] {
            assert!(text_of(&show).contains(part), "{part}: {show:?}");
        }
        for args in [
            json!({ "path": root, "object": "HEAD", "filePath": "옛글.txt" }),
            json!({ "path": root, "object": "HEAD:옛글.txt" }),
        ] {
            assert_eq!(
                text_of(&handle_show_git_revision(&args)),
                "가나다\r\n처",
                "{args}"
            );
        }
        let search =
            handle_show_git_revision(&json!({ "path": root, "object": ":/한글", "stat": true }));
        assert!(text_of(&search).contains("feat: 한글 추가"), "{search:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_show_reads_each_file_of_several_objects_alone() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-show-objects");
        let root = dir.display().to_string();
        let legacy = |text: &str| encode_text(text, EUC_KR, false).unwrap().into_owned();
        std::fs::write(dir.join("euc.txt"), legacy("천\nab 천 cd\n한글\n")).unwrap();
        std::fs::write(dir.join("utf.txt"), "é\n가\n").unwrap();
        std::fs::write(dir.join("tail.txt"), legacy("\n한글\n처")).unwrap();
        std::fs::write(dir.join("empty.txt"), "").unwrap();
        let wide: Vec<u8> = "wide\n".encode_utf16().flat_map(u16::to_le_bytes).collect();
        std::fs::write(dir.join("wide.txt"), wide).unwrap();
        run_git(&dir, &git_args(&["add", "."])).unwrap();
        run_git(&dir, &git_args(&["commit", "-qm", "test: 천"])).unwrap();
        let show = |objects: &[&str]| {
            let shown = handle_show_git_revision(&json!({ "path": root, "objects": objects }));
            assert!(!shown.is_error, "{shown:?}");
            text_of(&shown).to_string()
        };

        // 1. 파일만
        let (euc, utf) = ("천\nab 천 cd\n한글\n", "é\n가\n");
        for (objects, text) in [
            (vec!["HEAD:euc.txt", "HEAD:utf.txt"], format!("{euc}{utf}")),
            (vec!["HEAD:utf.txt", "HEAD:euc.txt"], format!("{utf}{euc}")),
            (
                vec!["HEAD:tail.txt", "HEAD:empty.txt", "HEAD:utf.txt"],
                format!("\n한글\n처{utf}"),
            ),
            (
                vec!["HEAD:wide.txt", "HEAD:utf.txt"],
                format!("wide\n{utf}"),
            ),
        ] {
            assert_eq!(show(&objects), text.trim_end(), "{objects:?}");
        }

        // 2. 커밋·폴더와 섞인 순서와 머리글
        let parts = |names: &[&str]| {
            let mut args = git_args(&["show", "--no-color", "--stat"]);
            args.extend(git_args(names));
            run_git(&dir, &args).unwrap()
        };
        let mixed = ["HEAD", "HEAD:euc.txt", "HEAD~1", "HEAD:", "HEAD:utf.txt"];
        let shown =
            handle_show_git_revision(&json!({ "path": root, "objects": mixed, "stat": true }));
        let commits = parts(&["HEAD", "HEAD~1", "HEAD:"]);
        let at = commits[1..].find("\ncommit ").unwrap() + 1;
        let expected = format!("{}{euc}{}{utf}", &commits[..at], &commits[at..]);
        assert_eq!(text_of(&shown), expected.trim_end());

        // 3. git 이 생략한 반복 커밋과 태그
        run_git(&dir, &git_args(&["tag", "light"])).unwrap();
        run_git(&dir, &git_args(&["tag", "-a", "noted", "-m", "test: 태그"])).unwrap();
        run_git(
            &dir,
            &git_args(&["tag", "-a", "filed", "-m", "test: 파일", "HEAD:tail.txt"]),
        )
        .unwrap();
        let hash = run_git(&dir, &git_args(&["rev-parse", "HEAD:tail.txt"])).unwrap();
        let tail = "\n한글\n처";
        let first = parts(&["HEAD"]);
        let note = parts(&["HEAD", "noted"]);
        let file_note = |text: &str| {
            let at = text.find("test: 파일").unwrap();
            text[at..].to_string()
        };
        for (objects, text) in [
            (
                vec!["HEAD", "HEAD:utf.txt", "HEAD", "HEAD:tail.txt"],
                format!("{first}{utf}{tail}"),
            ),
            (
                vec!["HEAD", "HEAD:euc.txt", "light", "HEAD:tail.txt"],
                format!("{first}{euc}{tail}"),
            ),
            (
                vec!["HEAD", "HEAD:euc.txt", "noted", "HEAD:tail.txt"],
                format!("{first}{euc}{}{tail}", &note[first.len()..]),
            ),
            (vec![hash.trim()], tail.to_string()),
            (vec!["HEAD:utf.txt", hash.trim()], format!("{utf}{tail}")),
        ] {
            let shown = handle_show_git_revision(
                &json!({ "path": root, "objects": objects, "stat": true }),
            );
            assert_eq!(text_of(&shown), text, "{objects:?}");
        }
        assert_eq!(file_note(&show(&["filed"])), format!("test: 파일\n{tail}"));
        let between = show(&["HEAD:euc.txt", "filed", "HEAD:utf.txt", "HEAD:tail.txt"]);
        assert_eq!(
            file_note(&between),
            format!("test: 파일\n{tail}{utf}{tail}")
        );

        // 4. 파일을 출력하지 않는 범위 조회
        let ranged = show(&["HEAD:tail.txt", "HEAD~1..HEAD"]);
        assert!(ranged.starts_with("commit "), "{ranged}");
        assert!(ranged.contains("+한글\n+처"), "{ranged}");

        // 5. 없는 객체
        let refused = handle_show_git_revision(
            &json!({ "path": root, "objects": ["HEAD:euc.txt", "HEAD:none.txt", "HEAD:utf.txt"] }),
        );
        assert!(refused.is_error, "{refused:?}");
        assert!(text_of(&refused).contains("none.txt"), "{refused:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn diff_text_ignores_color_and_diff_program_settings() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-plain");
        let root = dir.display().to_string();
        std::fs::write(dir.join(".gitattributes"), "*.txt diff=marked\n").unwrap();
        std::fs::write(dir.join("base.txt"), "two \n").unwrap();
        run_git(&dir, &git_args(&["commit", "-qam", "test: plain"])).unwrap();
        let reads = || {
            let diff = json!({ "path": root, "source": "HEAD~1", "target": "HEAD" });
            let mut texts = Vec::new();
            for shape in ["none", "stat", "nameOnly", "check"] {
                let mut args = diff.clone();
                args[shape] = json!(true);
                texts.push(text_of(&handle_show_git_diff(&args)).to_string());
            }
            for (object, stat) in [("HEAD", false), ("HEAD", true), ("HEAD:base.txt", false)] {
                let args = json!({ "path": root, "object": object, "stat": stat });
                texts.push(text_of(&handle_show_git_revision(&args)).to_string());
            }
            texts
        };
        let plain = reads();
        assert!(plain[0].contains("-one\n+two"), "{plain:?}");
        for (key, value) in [
            ("color.ui", "always"),
            ("color.diff", "always"),
            ("diff.external", "echo EXTERNAL"),
            ("diff.marked.command", "echo COMMAND"),
            ("diff.marked.textconv", "echo TEXTCONV"),
        ] {
            run_git(&dir, &git_args(&["config", key, value])).unwrap();
            assert_eq!(reads(), plain, "{key}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_diff_accepts_a_name_known_only_to_the_range() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-range-name");
        run_git(&dir, &git_args(&["rm", "s/both.txt"])).unwrap();
        run_git(&dir, &git_args(&["commit", "-m", "test: drop"])).unwrap();
        let sub = dir.join("s").display().to_string();
        let diff = handle_show_git_diff(&json!({
            "path": sub, "source": "HEAD~1", "target": "HEAD", "paths": ["both.txt"], "nameOnly": true
        }));
        assert_eq!(text_of(&diff), "s/both.txt", "{diff:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_diff_staged_keeps_its_revision() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-staged");
        std::fs::write(dir.join("base.txt"), "two\n").unwrap();
        run_git(&dir, &git_args(&["commit", "-am", "test: second"])).unwrap();
        let root = dir.display().to_string();
        for side in ["source", "target"] {
            let mut args = json!({ "path": root, "staged": true, "nameOnly": true });
            args[side] = json!("HEAD~1");
            assert_eq!(text_of(&handle_show_git_diff(&args)), "base.txt", "{side}");
        }
        for (source, target) in [("HEAD~1", json!("HEAD")), ("HEAD~1..HEAD", json!(null))] {
            let refused = handle_show_git_diff(
                &json!({ "path": root, "staged": true, "source": source, "target": target }),
            );
            assert!(refused.is_error, "{refused:?}");
            assert!(text_of(&refused).contains("one revision"), "{refused:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn revisions_are_never_read_as_file_names() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-revision");
        let root = dir.display().to_string();
        let diff = handle_show_git_diff(&json!({ "path": root, "source": "base.txt" }));
        assert!(diff.is_error, "{diff:?}");
        let show = handle_show_git_revision(&json!({ "path": root, "object": "base.txt" }));
        assert!(show.is_error, "{show:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[cfg(windows)]
    #[test]
    fn git_diff_names_past_the_command_line_are_refused_by_size() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-diff-many");
        let names: Vec<String> = (0..1500)
            .map(|index| format!("generated-file-with-a-long-name-{index:05}.txt"))
            .collect();
        let diff =
            handle_show_git_diff(&json!({ "path": dir.display().to_string(), "paths": names }));
        assert!(diff.is_error, "{diff:?}");
        assert!(text_of(&diff).contains("too long"), "{diff:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn git_show_file_path_is_read_from_the_requested_folder() {
        let dir = temp_repo_with_subfolder("rust-fs-mcp-show-sub");
        std::fs::write(dir.join("s/both.txt"), "sub\n").unwrap();
        run_git(&dir, &git_args(&["commit", "-am", "test: sub"])).unwrap();
        let show = |path: &Path, file: &str| {
            handle_show_git_revision(
                &json!({ "path": path.display().to_string(), "object": "HEAD", "filePath": file }),
            )
        };
        // object 를 주지 않으면 HEAD
        let latest = handle_show_git_revision(
            &json!({ "path": dir.display().to_string(), "filePath": "s/both.txt" }),
        );
        assert_eq!(text_of(&latest), "sub");
        assert_eq!(latest.structured.unwrap()["object"], "HEAD");
        assert_eq!(text_of(&show(&dir.join("s"), "both.txt")), "sub");
        assert_eq!(text_of(&show(&dir.join("s"), "../both.txt")), "one");
        assert_eq!(text_of(&show(&dir, "s/both.txt")), "sub");
        let refused = show(&dir.join("s"), "base.txt");
        assert!(refused.is_error, "{refused:?}");
        assert!(
            text_of(&refused).contains("requested folder s"),
            "{refused:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

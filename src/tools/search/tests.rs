//! tests.rs
//! tools::search::tests
//!
//! End-to-end search-file-contents handler tests over temp trees outside target/.
//!

use super::*;

// 요청 경로가 OS 표기일 때의 헤딩
#[cfg(windows)]
const NATIVE_HEADING: &str = "./sub\\a.txt";
#[cfg(not(windows))]
const NATIVE_HEADING: &str = "./sub/a.txt";

fn temp_dir(prefix: &str) -> std::path::PathBuf {
    // target/ 아래를 피해야 default_excludes(=heavy dir 판정) 경로가 유지된다.
    let dir = std::env::temp_dir().join(format!(
        "{prefix}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
fn first_backend(result: &RawResult) -> String {
    result.structured.clone().unwrap()["results"][0]["data"]["backend"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

// 출력 방식 시험 폴더: a.txt 세 줄, sub/b.txt 한 줄, c.txt 없음
fn output_mode_dir(prefix: &str) -> std::path::PathBuf {
    let dir = temp_dir(prefix);
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(
        dir.join("a.txt"),
        "needle1 needle2\r\nplain\r\nneedle3\r\nneedle4\r\n",
    )
    .unwrap();
    std::fs::write(dir.join("sub").join("b.txt"), "other\nneedle5\n").unwrap();
    std::fs::write(dir.join("c.txt"), "other\n").unwrap();
    dir
}
fn search_mode(path: &std::path::Path, pattern: &str, options: Value) -> (String, Value) {
    let mut item = options;
    item["path"] = json!(path.display().to_string().replace('\\', "/"));
    item["pattern"] = json!(pattern);
    let found = search_item(&item, 30_000, false);
    assert!(!found.is_error, "{found:?}");
    let text = found.content[0]["text"].as_str().unwrap().to_string();
    (text, found.structured.unwrap())
}

#[test]
fn missing_pattern_is_error() {
    let result = handle_search_file_contents(&json!({ "items": [{ "path": "." }] }));
    assert!(result.is_error);
}

#[test]
fn line_range_args_get_targeted_hint() {
    let result = handle_search_file_contents(
        &json!({ "items": [{ "path": ".", "start_line": 3, "line_count": 2 }] }),
    );
    assert!(result.is_error);
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("read-file-lines"), "{text}");
}

#[test]
fn invalid_regex_falls_back_to_literal() {
    // "sendCancel(" 는 regex 파스 오류 → 리터럴 폴백 매치.
    let dir = temp_dir("rust-fs-mcp-litfb");
    std::fs::write(dir.join("sample.txt"), "call sendCancel( now\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "sendCancel(" }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("sendCancel("), "{text}");
    // 라벨에 파스 오류 요지가 실려 패턴 교정이 가능해야 한다.
    let backend = first_backend(&result);
    assert!(backend.contains("literal fallback"), "{result:?}");
    assert!(backend.contains("unclosed group"), "{backend}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn groups_lines_under_file_headings_with_context() {
    let dir = temp_dir("rust-fs-mcp-heading");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let file = dir.join("sub").join("a.txt");
    std::fs::write(&file, "ctx before\nneedle hit\nctx after\n").unwrap();
    let native = dir.display().to_string();
    let slashed = native.replace('\\', "/");

    // 1. 루트 아래 헤딩 (요청 경로의 구분자)
    for (path, heading) in [(&slashed, "./sub/a.txt"), (&native, NATIVE_HEADING)] {
        let found = regex_item(&json!({ "path": path, "pattern": "needle", "contextLines": 1 }));
        let text = found.content[0]["text"].as_str().unwrap_or_default();
        assert_eq!(
            text,
            format!("{heading}\n1-ctx before\n2:needle hit\n3-ctx after")
        );
    }

    // 2. 파일 하나는 헤딩 없이, 항목 줄이 파일 이름
    let path = file.display().to_string();
    let result = handle_search_file_contents(&json!({
        "items": [{ "path": path, "pattern": "needle", "contextLines": 1 }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    let expected = format!("- [1] OK {path}\n1-ctx before\n2:needle hit\n3-ctx after");
    assert!(text.ends_with(&expected), "{text}");

    // 3. totalCount: 매치 줄만 (헤딩·컨텍스트 제외)
    let structured = result.structured.clone().unwrap();
    assert_eq!(
        structured["results"][0]["data"]["totalCount"], 1,
        "{structured}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn default_excludes_skip_heavy_dirs() {
    let dir = temp_dir("rust-fs-mcp-heavy");
    std::fs::create_dir_all(dir.join("node_modules").join("pkg")).unwrap();
    std::fs::create_dir_all(dir.join("target")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(
        dir.join("node_modules").join("pkg").join("dep.js"),
        "needle\n",
    )
    .unwrap();
    std::fs::write(dir.join("target").join("out.txt"), "needle\n").unwrap();
    std::fs::write(dir.join("src").join("app.js"), "needle\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle" }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("app.js"), "{text}");
    assert!(!text.contains("dep.js"), "{text}");
    assert!(!text.contains("out.txt"), "{text}");

    // noDefaultExcludes:true 면 산출물 디렉터리도 검색된다.
    let all = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "noDefaultExcludes": true }]
    }));
    let text = all.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("dep.js"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn max_results_caps_match_and_context_lines() {
    let dir = temp_dir("rust-fs-mcp-maxres");
    let body: String = (1..=50)
        .map(|index| format!("needle line {index}\n"))
        .collect();
    std::fs::write(dir.join("many.txt"), body).unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "maxResults": 5, "contextLines": 0 }]
    }));
    assert!(!result.is_error, "{result:?}");
    let structured = result.structured.clone().unwrap();
    // totalCount: 보인 수가 아닌 전체 매치 줄 (헤딩 제외)
    assert_eq!(
        structured["results"][0]["data"]["totalCount"], 50,
        "{structured}"
    );
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("5 of 50 matching lines shown"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn max_results_counts_matches_and_keeps_their_context() {
    let dir = temp_dir("rust-fs-mcp-maxres-context");
    std::fs::write(dir.join("a.txt"), "l1\nl2\nl3\nneedle\nl5\nl6\nl7\n").unwrap();
    std::fs::write(
        dir.join("b.txt"),
        "needle 1\nb2\nb3\nb4\nneedle 5\nneedle 6\nb7\n",
    )
    .unwrap();
    let search = |root: &std::path::Path, max: usize, context: usize| {
        let result = regex_item(&json!({
            "path": root.display().to_string(),
            "pattern": "needle",
            "maxResults": max,
            "contextLines": context
        }));
        let data = result.structured.clone().unwrap();
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        // 안내·헤딩 제외
        let rows: Vec<String> = text
            .lines()
            .filter(|line| line.starts_with(|first: char| first.is_ascii_digit()))
            .map(str::to_string)
            .collect();
        (
            rows,
            data["totalCount"].clone(),
            data["limitReached"] == true,
        )
    };

    let first = ["2-l2", "3-l3", "4:needle", "5-l5", "6-l6"];
    assert_eq!(
        search(&dir, 1, 2),
        (first.map(str::to_string).to_vec(), json!(4), true)
    );
    // 파일 경계 절단과 단일 파일 절단이 같은 줄
    let head = ["1:needle 1", "2-b2", "3-b3"];
    let (rows, total, limited) = search(&dir, 2, 2);
    assert_eq!(rows, [&first[..], &head[..]].concat());
    assert_eq!((total, limited), (json!(4), true));
    assert_eq!(search(&dir.join("b.txt"), 1, 2).0, head);
    // 상한 다음 매치에서 뒤쪽 컨텍스트 종료
    let (rows, total, _) = search(&dir.join("b.txt"), 2, 1);
    assert_eq!(rows, ["1:needle 1", "2-b2", "4-b4", "5:needle 5"]);
    assert_eq!(total, 3);
    assert_eq!(
        search(&dir, 3, 1).0,
        [
            "3-l3",
            "4:needle",
            "5-l5",
            "1:needle 1",
            "2-b2",
            "4-b4",
            "5:needle 5"
        ]
    );
    assert!(!search(&dir, 5, 1).2);
    assert_eq!(search(&dir, 0, 2), (Vec::new(), json!(0), true));

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn before_and_after_lines_set_one_side_each() {
    let dir = temp_dir("rust-fs-mcp-sided-context");
    std::fs::write(dir.join("a.txt"), "l1\nl2\nl3\nneedle\nl5\nl6\nl7\n").unwrap();
    std::fs::write(
        dir.join("b.txt"),
        "needle 1\nb2\nb3\nb4\nneedle 5\nneedle 6\nb7\n",
    )
    .unwrap();
    let search = |name: &str, options: Value| {
        let mut item = options;
        item["path"] = json!(dir.join(name).display().to_string());
        item["pattern"] = json!("needle");
        let result = regex_item(&item);
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        let rows: Vec<String> = text
            .lines()
            .filter(|line| line.starts_with(|first: char| first.is_ascii_digit()))
            .map(str::to_string)
            .collect();
        (
            rows,
            result.structured.clone().unwrap()["totalCount"].clone(),
        )
    };

    // 1. 한쪽만, contextLines 와 함께
    let sides = [
        (json!({ "afterLines": 1 }), &["4:needle", "5-l5"][..]),
        (
            json!({ "beforeLines": 2 }),
            &["2-l2", "3-l3", "4:needle"][..],
        ),
        (
            json!({ "afterLines": 2, "contextLines": 1 }),
            &["3-l3", "4:needle", "5-l5", "6-l6"][..],
        ),
        (
            json!({ "beforeLines": 0, "contextLines": 1 }),
            &["4:needle", "5-l5"][..],
        ),
    ];
    for (options, expected) in sides {
        assert_eq!(search("a.txt", options.clone()).0, expected, "{options}");
    }

    // 2. 상한: 뒤쪽 문맥은 다음 매치 앞에서 끝, 전체 수 유지
    let trail = ["1:needle 1", "2-b2", "3-b3", "4-b4"];
    let capped = search("b.txt", json!({ "afterLines": 9, "maxResults": 1 }));
    assert_eq!(capped, (trail.map(str::to_string).to_vec(), json!(3)));
    let both = search("", json!({ "afterLines": 3, "maxResults": 2 }));
    let first = ["4:needle", "5-l5", "6-l6", "7-l7"];
    assert_eq!(both.0, [first, trail].concat());
    assert_eq!(both.1, 4);
    // 겹치는 매치는 한 번씩
    let (rows, total) = search("b.txt", json!({ "afterLines": 3 }));
    assert_eq!(rows.len(), 7, "{rows:?}");
    assert_eq!(total, 3);

    // 3. 격리 워커의 같은 결과
    let item = json!({
        "path": dir.join("b.txt").display().to_string(),
        "pattern": "needle(?= 5)",
        "afterLines": 1
    });
    let reply = run_isolated_search(&json!({ "item": item, "byteBudget": 10_000 })).unwrap();
    let text = reply["content"][0]["text"].as_str().unwrap_or_default();
    assert_eq!(text, "5:needle 5\n6-needle 6");

    // 4. 예산에 잘린 뒤쪽 문맥
    let path = dir.join("a.txt").display().to_string();
    // 매치 줄, 문맥 한 줄까지의 예산
    let budget = "4:needle\n".len() + "5-l5\n".len();
    let item = json!({ "path": path, "pattern": "needle", "afterLines": 3 });
    let cut = search_item(&item, budget, false);
    let text = cut.content[0]["text"].as_str().unwrap_or_default();
    let note = "[1 of 1 matching lines shown, but the output budget cut context lines";
    assert!(text.starts_with(note), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn single_file_root_searches_that_file() {
    let dir = temp_dir("rust-fs-mcp-singlefile");
    let file = dir.join("only.rs");
    std::fs::write(&file, "fn needle_here() {}\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": file.display().to_string(), "pattern": "needle_here" }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:fn needle_here() {}"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_pattern_narrows_targets() {
    let dir = temp_dir("rust-fs-mcp-filepat");
    std::fs::write(dir.join("a.rs"), "needle\n").unwrap();
    std::fs::write(dir.join("b.js"), "needle\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "filePattern": "*.rs" }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("a.rs"), "{text}");
    assert!(!text.contains("b.js"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn lookaround_and_backreferences_match_via_fancy_engine() {
    let dir = temp_dir("rust-fs-mcp-fancy");
    std::fs::write(
        dir.join("a.txt"),
        "foo bar\nbaz bar\nhello hello\nhi there\n",
    )
    .unwrap();

    // lookbehind: "foo "가 앞선 "bar"만 매치되고 접두 텍스트는 결과에 실리지 않는다.
    let look = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "(?<=foo )bar", "contextLines": 0 }]
    }));
    assert!(!look.is_error, "{look:?}");
    let text = look.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:foo bar"), "{text}");
    assert!(!text.contains("2:baz bar"), "{text}");
    assert!(first_backend(&look).contains("fancy"), "{look:?}");

    // 부정형 lookbehind: "foo "가 앞서지 '않는' "bar"만 매치.
    let neg = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "(?<!foo )bar", "contextLines": 0 }]
    }));
    assert!(!neg.is_error, "{neg:?}");
    let text = neg.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("2:baz bar"), "{text}");
    assert!(!text.contains("1:foo bar"), "{text}");

    // backreference: 같은 단어가 반복된 줄만 매치.
    let backref = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": r"\b(\w+) \1\b", "contextLines": 0 }]
    }));
    assert!(!backref.is_error, "{backref:?}");
    let text = backref.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("3:hello hello"), "{text}");
    assert!(!text.contains("hi there"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn explicit_literal_matches_fixed_string_only() {
    let dir = temp_dir("rust-fs-mcp-literal");
    // "foo.bar"는 유효한 regex이기도 해서 자동 폴백이 없다: literal:true만이 정확한 계약.
    std::fs::write(dir.join("a.txt"), "foo.bar\nfooXbar\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "foo.bar", "literal": true, "contextLines": 0 }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:foo.bar"), "{text}");
    assert!(!text.contains("fooXbar"), "{text}");
    assert!(first_backend(&result).contains("(literal)"), "{result:?}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn word_match_bounds_ascii_and_korean_words() {
    let dir = temp_dir("rust-fs-mcp-word");
    std::fs::write(
        dir.join("a.txt"),
        "cat\nconcatenate\n가나 이후\n가나다 이후\n",
    )
    .unwrap();

    let ascii = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "cat", "wordMatch": true, "contextLines": 0 }]
    }));
    assert!(!ascii.is_error, "{ascii:?}");
    let text = ascii.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:cat"), "{text}");
    assert!(!text.contains("concatenate"), "{text}");

    // Rust regex의 \b는 Unicode-aware: 완성형 음절 경계도 단어 경계로 성립한다.
    let korean = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "가나", "wordMatch": true, "contextLines": 0 }]
    }));
    assert!(!korean.is_error, "{korean:?}");
    let text = korean.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("3:가나 이후"), "{text}");
    assert!(!text.contains("가나다"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn multiline_lets_patterns_span_lines() {
    let dir = temp_dir("rust-fs-mcp-multiline");
    std::fs::write(
        dir.join("a.rs"),
        "alpha\nfn demo(\n  arg: u32,\n) -> bool {\nomega\n",
    )
    .unwrap();

    // 기본(라인 지향)에서는 `.`이 개행을 매치하지 않아 줄 경계를 넘는 매치가 없다.
    let single = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": r"fn demo\(.*?\) -> bool", "contextLines": 0 }]
    }));
    assert!(!single.is_error, "{single:?}");
    let text = single.content[0]["text"].as_str().unwrap_or_default();
    assert!(!text.contains("fn demo"), "{text}");

    let multi = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": r"fn demo\(.*?\) -> bool", "multiline": true, "contextLines": 0 }]
    }));
    assert!(!multi.is_error, "{multi:?}");
    let text = multi.content[0]["text"].as_str().unwrap_or_default();
    // 매치가 걸친 줄들이 실제 줄번호로 분해되어 나온다.
    assert!(text.contains("2:fn demo("), "{text}");
    assert!(text.contains("3:  arg: u32,"), "{text}");
    assert!(text.contains("4:) -> bool {"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn missing_root_names_the_nearest_entries() {
    let dir = temp_dir("rust-fs-mcp-missing-hint");
    std::fs::create_dir_all(dir.join("render-tools")).unwrap();
    let missing = dir.join("render-tool").display().to_string();
    let item = json!({ "items": [{ "path": missing, "pattern": "x" }] });
    for result in [
        handle_search_file_contents(&item),
        handle_find_paths_by_attributes(&item),
    ] {
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(
            text.contains(&format!("Path does not exist: {missing}; nearest existing"))
                && text.contains("closest entries: render-tools/"),
            "{text}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn missing_root_is_an_error_not_zero_matches() {
    let missing = std::env::temp_dir().join("rust-fs-mcp-definitely-missing-root");
    let result = handle_search_file_contents(&json!({
        "items": [{ "path": missing.display().to_string(), "pattern": "x" }]
    }));
    assert!(result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Path does not exist"), "{text}");
}

#[test]
fn gitignore_is_respected_inside_a_repo_by_default() {
    let dir = temp_dir("rust-fs-mcp-gitignore");
    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&dir)
        .status()
        .unwrap();
    assert!(init.success());
    std::fs::create_dir_all(dir.join("dist")).unwrap();
    std::fs::write(dir.join(".gitignore"), "dist/\n").unwrap();
    std::fs::write(dir.join("dist").join("bundle.js"), "needle\n").unwrap();
    std::fs::write(dir.join("app.js"), "needle\n").unwrap();

    let default = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0 }]
    }));
    let text = default.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("app.js"), "{text}");
    assert!(!text.contains("bundle.js"), "{text}");

    let all = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0, "respectGitignore": false }]
    }));
    let text = all.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("bundle.js"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn long_lines_are_clipped_around_the_match() {
    let dir = temp_dir("rust-fs-mcp-clip");
    std::fs::write(
        dir.join("min.js"),
        format!("{}needle{}\n", "a".repeat(100_000), "b".repeat(100_000)),
    )
    .unwrap();
    std::fs::write(dir.join("z.js"), "needle tail\n").unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0 }]
    }));
    assert!(!result.is_error, "{result:?}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("needle"), "{text}");
    assert!(text.contains("[line clipped: 200006 chars]"), "{text}");
    assert!(text.contains("1:needle tail"), "{text}");
    assert!(text.len() < 5_000, "{}", text.len());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn smart_case_applies_only_without_explicit_ignore_case() {
    let dir = temp_dir("rust-fs-mcp-smartcase");
    std::fs::write(dir.join("a.txt"), "Needle upper\nneedle lower\n").unwrap();
    let search = |pattern: &str, ignore_case: Option<bool>| {
        let mut item =
            json!({ "path": dir.display().to_string(), "pattern": pattern, "contextLines": 0 });
        if let Some(flag) = ignore_case {
            item["ignoreCase"] = json!(flag);
        }
        let result = handle_search_file_contents(&json!({ "items": [item] }));
        result.content[0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    let lower = search("needle", None);
    assert!(
        lower.contains("1:Needle upper") && lower.contains("2:needle lower"),
        "{lower}"
    );
    let upper = search("Needle", None);
    assert!(
        upper.contains("1:Needle upper") && !upper.contains("needle lower"),
        "{upper}"
    );
    let forced = search("Needle", Some(true));
    assert!(forced.contains("2:needle lower"), "{forced}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn dropped_context_is_flagged_when_every_match_is_shown() {
    let dir = temp_dir("rust-fs-mcp-context-cut");
    let tail = "x".repeat(2_000);
    let body: String = (1..=80).map(|index| format!("{index} {tail}\n")).collect();
    std::fs::write(dir.join("one.txt"), format!("needle\n{body}")).unwrap();
    let search = |context: u64| {
        let item = json!({ "path": dir.display().to_string(), "pattern": "needle", "contextLines": context, "maxColumns": 0 });
        regex_item(&item)
    };
    let cut = search(60);
    let text = cut.content[0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("[1 of 1 matching lines shown, but the output budget cut context lines"),
        "{}",
        &text[..100]
    );
    assert_eq!(cut.structured.unwrap()["limitReached"], true);
    let whole = search(2);
    assert!(whole.structured.unwrap()["limitReached"].is_null());

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn output_budget_stops_collection_and_flags_limit_reached() {
    let dir = temp_dir("rust-fs-mcp-budget-stop");
    let body: String = (1..=20_000)
        .map(|index| format!("needle line {index}\n"))
        .collect();
    std::fs::write(dir.join("many.txt"), body).unwrap();

    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0 }]
    }));
    assert!(!result.is_error, "{result:?}");
    let data = &result.structured.as_ref().unwrap()["results"][0]["data"];
    assert_eq!(data["limitReached"], true, "{data}");
    assert_eq!(data["totalCount"], 20_000, "{data}");
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    let note = text
        .lines()
        .find(|line| line.starts_with('['))
        .unwrap_or_default();
    assert!(
        note.contains("of 20000 matching lines shown")
            && note.contains("the output budget is full"),
        "{note}"
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn max_results_cut_reports_the_total_and_fits_the_advice() {
    let dir = temp_dir("rust-fs-mcp-cut-total");
    let file = dir.join("server.log");
    std::fs::write(&file, "ERROR a\n".repeat(13)).unwrap();
    for path in [&file, &dir] {
        let result = handle_search_file_contents(&json!({
            "items": [{ "path": path.display().to_string(), "pattern": "ERROR", "maxResults": 5 }]
        }));
        let data = &result.structured.as_ref().unwrap()["results"][0]["data"];
        assert_eq!(data["totalCount"], 13, "{data}");
        assert_eq!(data["limitReached"], true, "{data}");
        assert!(data["totalAtLeast"].is_null(), "{data}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        let note = "[5 of 13 matching lines shown; raise maxResults to see more]";
        assert!(text.contains(note), "{text}");
    }

    // 기한이 지난 재집계는 하한
    let item = json!({ "path": file.display().to_string(), "pattern": "ERROR" });
    let prepared = prepare_search(&item, usize::MAX).unwrap().unwrap();
    let past = Some(Instant::now());
    let (_, complete) = count_matches(&prepared.spec, &prepared.matcher, past, false).unwrap();
    assert!(!complete);
    assert_eq!(
        describe_cut(5, 12, false, OutputMode::Content, CutBy::MaxResults),
        "[5 of at least 12 matching lines shown; raise maxResults to see more]"
    );
    // 큰 문맥이 예산을 채운 폴더 검색
    let wide = describe_cut(0, 2, true, OutputMode::Content, CutBy::TreeBudget(350));
    let usual = describe_cut(0, 2, true, OutputMode::Content, CutBy::TreeBudget(2));
    assert!(wide.contains("fewer context lines"), "{wide}");
    assert!(!usual.contains("context"), "{usual}");

    std::fs::remove_dir_all(&dir).unwrap();
}

// 항목 하나의 본문 (컨텍스트 없음)
fn search_text(item: Value) -> String {
    let mut item = item;
    item["contextLines"] = json!(0);
    let found = search_item(&item, 30_000, false);
    assert!(!found.is_error, "{found:?}");
    found.content[0]["text"].as_str().unwrap().to_string()
}

#[test]
fn zero_max_results_is_refused_like_path_find() {
    for (tool, item) in [
        (
            "search-file-contents",
            json!({ "path": ".", "pattern": "needle", "maxResults": 0 }),
        ),
        (
            "find-paths-by-attributes",
            json!({ "path": ".", "glob": "*.rs", "maxResults": 0 }),
        ),
    ] {
        let refused = crate::tools::dispatch_tool_call(tool, Some(json!({ "items": [item] })));
        assert_eq!(dispatch_status(&refused), "error", "{refused}");
        assert!(
            refused.to_string().contains("must be at least 1"),
            "{refused}"
        );
    }
}

#[test]
fn one_huge_line_is_clipped_and_the_search_goes_on() {
    let dir = temp_dir("rust-fs-mcp-huge-line");
    let huge = format!("{}needle{}\n", "a".repeat(70_000), "b".repeat(70_000));
    std::fs::write(dir.join("min.js"), format!("{huge}needle after\n")).unwrap();
    // 예산 안에 드는 긴 줄은 그대로
    let whole = format!("needle{}", "c".repeat(9_000));
    std::fs::write(dir.join("z.js"), format!("{whole}\n")).unwrap();
    let root = dir.display().to_string();
    for columns in [0, 200_000] {
        let item = json!({ "path": root, "pattern": "needle", "maxColumns": columns });
        let text = search_text(item);
        assert!(text.contains("[line clipped: 140006 chars]"), "{text}");
        assert!(text.contains("aneedleb"), "{text}");
        assert!(text.contains("2:needle after"), "{text}");
        assert!(text.ends_with(&format!("1:{whole}")), "{columns}");
        assert!(!text.contains("[stopped"), "{text}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_named_carriage_return_matches_the_crlf_end() {
    let dir = temp_dir("rust-fs-mcp-named-cr");
    std::fs::write(dir.join("crlf.txt"), "foo\r\nfoo bar\r\nfoo \r\n").unwrap();
    std::fs::write(dir.join("lf.txt"), "foo\nfoo bar\n").unwrap();
    let root = dir.display().to_string();
    let rows = |pattern: &str, extra: Value| {
        let mut item = json!({ "path": root, "pattern": pattern });
        item.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        search_text(item)
            .lines()
            .filter(|line| line.contains(".txt:") || line.starts_with(|c: char| c.is_ascii_digit()))
            .filter_map(|line| {
                line.split_once(":foo")
                    .map(|(number, _)| number.to_string())
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    // 두 파일의 줄 번호 (crlf.txt 먼저)
    assert_eq!(rows(r"foo\r", json!({})), "1");
    assert_eq!(rows(r"\r$", json!({})), "1 2 3");
    assert_eq!(rows(r"foo\x0D", json!({})), "1");
    assert_eq!(rows("foo\r", json!({ "literal": true })), "1");
    assert_eq!(rows(r"foo(?=\r)", json!({})), "1");
    // CR을 적은 패턴의 $는 CR 뒤에만 성립
    assert_eq!(rows(r"[^\r\n]*bar$", json!({})), "2");
    assert_eq!(rows(r"foo[\s\r\n]+", json!({})), "1 2 3 2");
    // CR을 적지 않은 패턴은 줄 끝 CR을 못 봄
    assert_eq!(rows(r"foo\s$", json!({})), "3");
    assert_eq!(rows(r"foo$", json!({})), "1 1");
    assert_eq!(rows(r"foo(?=\s)", json!({})), "2 3 2");
    // multiline의 $는 CR과 LF 사이를 못 가리킴
    let missed = search_text(json!({ "path": root, "pattern": r"foo\r$", "multiline": true }));
    assert!(missed.contains(r"write \r\n for \r$"), "{missed}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_named_carriage_return_is_not_shown() {
    let dir = temp_dir("rust-fs-mcp-shown-cr");
    let long = format!("{}needle\r\n", "a".repeat(9_000));
    std::fs::write(dir.join("a.txt"), format!("before\r\n{long}after\r\n")).unwrap();
    for pattern in [r"needle\r$", r"needle(?=\r)"] {
        let found = dispatch_search(json!({
            "path": dir.display().to_string(), "pattern": pattern, "contextLines": 1, "maxColumns": 100
        }));
        let text = dispatch_text(&found);
        assert!(!text.contains('\r'), "{text:?}");
        for part in ["1-before\n", "aneedle [line clipped", "\n3-after"] {
            assert!(text.contains(part), "{part:?}: {text:?}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn results_are_sorted_by_path() {
    let dir = temp_dir("rust-fs-mcp-sorted");
    for name in ["c.txt", "a.txt", "b.txt"] {
        std::fs::write(dir.join(name), "needle\n").unwrap();
    }
    let result = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0 }]
    }));
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    let order: Vec<usize> = ["a.txt", "b.txt", "c.txt"]
        .iter()
        .map(|name| text.find(name).unwrap())
        .collect();
    assert!(order[0] < order[1] && order[1] < order[2], "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn euc_kr_files_are_searchable_and_readable() {
    let dir = temp_dir("rust-fs-mcp-euckr-search");
    // "한글 needle" in EUC-KR.
    std::fs::write(
        dir.join("legacy.txt"),
        [
            0xC7, 0xD1, 0xB1, 0xDB, b' ', b'n', b'e', b'e', b'd', b'l', b'e', b'\n',
        ],
    )
    .unwrap();

    let ascii = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "needle", "contextLines": 0 }]
    }));
    let text = ascii.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:한글 needle"), "{text}");

    let korean = handle_search_file_contents(&json!({
        "items": [{ "path": dir.display().to_string(), "pattern": "한글", "contextLines": 0, "encoding": "euc-kr" }]
    }));
    assert!(!korean.is_error, "{korean:?}");
    let text = korean.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("1:한글 needle"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

// 공개 dispatch 경유 단일 항목 검색
fn dispatch_search(item: Value) -> Value {
    crate::tools::dispatch_tool_call("search-file-contents", Some(json!({ "items": [item] })))
}
fn dispatch_status(response: &Value) -> &str {
    response["_meta"]["fsMcpResult"]["status"]
        .as_str()
        .unwrap_or_default()
}
fn dispatch_text(response: &Value) -> &str {
    response["structuredContent"]["data"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
}
fn dispatch_backend(response: &Value) -> &str {
    response["structuredContent"]["data"]["structuredContent"]["results"][0]["data"]["backend"]
        .as_str()
        .unwrap_or_default()
}

#[test]
fn files_with_matches_lists_each_file_once() {
    let dir = output_mode_dir("rust-fs-mcp-mode-files");
    let mode = json!({ "outputMode": "files_with_matches", "contextLines": 3 });
    let (text, fields) = search_mode(&dir, "needle", mode.clone());
    assert_eq!(text, "./a.txt\n./sub/b.txt");
    assert_eq!(fields["totalCount"], 2);

    // 파일 하나는 요청한 경로
    let file = dir.join("a.txt");
    let (text, _) = search_mode(&file, "needle", mode);
    assert_eq!(text, file.display().to_string().replace('\\', "/"));

    // 상한은 파일 수
    let capped = json!({ "outputMode": "files_with_matches", "maxResults": 1 });
    let (text, fields) = search_mode(&dir, "needle", capped);
    let note = "[1 of 2 files shown; raise maxResults to see more]";
    assert_eq!(text, format!("{note}\n./a.txt"));
    assert_eq!(fields["totalCount"], 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn count_sums_matching_lines_past_the_shown_files() {
    let dir = output_mode_dir("rust-fs-mcp-mode-count");
    let (text, fields) = search_mode(&dir, "needle", json!({ "outputMode": "count" }));
    assert_eq!(text, "./a.txt:3\n./sub/b.txt:1");
    assert_eq!(fields["totalCount"], 4);
    assert_eq!(fields["fileCount"], 2);
    assert!(fields["limitReached"].is_null(), "{fields}");

    // 파일 하나는 수만
    let one = search_mode(
        &dir.join("a.txt"),
        "needle",
        json!({ "outputMode": "count" }),
    );
    assert_eq!(one.0, "3");

    // 보인 파일 뒤까지 합계
    let capped = json!({ "outputMode": "count", "maxResults": 1 });
    let (text, fields) = search_mode(&dir, "needle", capped);
    let note = "[1 of 2 files shown; raise maxResults to see more]";
    assert_eq!(text, format!("{note}\n./a.txt:3"));
    assert_eq!(fields["totalCount"], 4);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_matching_returns_every_matched_part() {
    let dir = output_mode_dir("rust-fs-mcp-mode-parts");
    let (text, fields) = search_mode(
        &dir,
        r"needle\d|x*",
        json!({ "outputMode": "only_matching" }),
    );
    let expected = "./a.txt\n1:needle1\n1:needle2\n3:needle3\n4:needle4\n./sub/b.txt\n2:needle5";
    assert_eq!(text, expected);
    assert_eq!(fields["totalCount"], 5);

    // 여러 줄에 걸친 일치와 상한 뒤 전체 수
    let spans = json!({ "outputMode": "only_matching", "multiline": true });
    let (text, _) = search_mode(&dir, r"plain\r\nneedle", spans);
    assert_eq!(text, "./a.txt\n2:plain\n3:needle");
    let capped = json!({ "outputMode": "only_matching", "maxResults": 1 });
    let (text, fields) = search_mode(&dir, r"needle\d", capped);
    assert!(
        text.starts_with("[1 of 5 matches shown; raise maxResults"),
        "{text}"
    );
    assert!(text.ends_with("./a.txt\n1:needle1"), "{text}");
    assert_eq!(fields["totalCount"], 5);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn invert_match_returns_the_other_lines() {
    let dir = output_mode_dir("rust-fs-mcp-mode-invert");
    let (text, fields) = search_mode(&dir, "needle", json!({ "invertMatch": true }));
    assert_eq!(
        text,
        "./a.txt\n2:plain\n./c.txt\n1:other\n./sub/b.txt\n1:other"
    );
    assert_eq!(fields["totalCount"], 3);
    let counted = json!({ "invertMatch": true, "outputMode": "count" });
    let (text, _) = search_mode(&dir, "needle", counted);
    assert_eq!(text, "./a.txt:1\n./c.txt:1\n./sub/b.txt:1");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn output_modes_pass_dispatch_and_refuse_impossible_pairs() {
    let dir = output_mode_dir("rust-fs-mcp-mode-dispatch");
    let path = dir.display().to_string();
    // look-around 는 격리 워커
    let listed = dispatch_search(json!({
        "path": path, "pattern": "needle(?=5)", "output_mode": "files_with_matches"
    }));
    assert_eq!(dispatch_status(&listed), "success", "{listed}");
    let text = dispatch_text(&listed);
    assert!(
        text.contains("b.txt") && !text.contains("a.txt\n"),
        "{text}"
    );
    let inverted = dispatch_search(json!({ "path": path, "pattern": "needle", "-v": true }));
    assert!(dispatch_text(&inverted).contains("2:plain"), "{inverted}");
    for refused in [
        json!({ "path": path, "pattern": "x", "outputMode": "only_matching", "invertMatch": true }),
        json!({ "path": path, "pattern": "n(?=e)", "outputMode": "only_matching", "multiline": true }),
        json!({ "path": path, "pattern": "x", "outputMode": "lines" }),
    ] {
        let reply = dispatch_search(refused);
        assert_eq!(dispatch_status(&reply), "error", "{reply}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn output_modes_hold_for_legacy_text_binaries_and_a_full_budget() {
    // 1. EUC-KR 줄의 일치 부분 ("한글 needle")
    let dir = temp_dir("rust-fs-mcp-mode-edges");
    std::fs::write(dir.join("a.txt"), b"\xC7\xD1\xB1\xDB needle\n").unwrap();
    std::fs::write(dir.join("b.bin"), b"\0\0\x01needle\n").unwrap();
    let parts = json!({ "outputMode": "only_matching" });
    let (text, _) = search_mode(&dir, "한글 n", parts);
    assert!(text.ends_with("./a.txt\n1:한글 n"), "{text}");

    // 2. 바이너리는 세지 않고 이름만 알림
    let (text, fields) = search_mode(&dir, "needle", json!({ "outputMode": "count" }));
    assert!(text.contains("1 binary file (b.bin)"), "{text}");
    assert!(text.ends_with("./a.txt:1"), "{text}");
    assert_eq!(fields["fileCount"], 1);

    // 3. 결과 없음
    let (_, fields) = search_mode(&dir, "absent", json!({ "outputMode": "count" }));
    assert_eq!(fields["totalCount"], 0);

    // 4. 예산이 차도 합계는 전체
    for index in 0..50 {
        std::fs::write(dir.join(format!("n{index:02}.txt")), "needle\nneedle\n").unwrap();
    }
    let item =
        json!({ "path": dir.display().to_string(), "pattern": "needle", "outputMode": "count" });
    let cut = search_item(&item, 200, false);
    let fields = cut.structured.unwrap();
    assert_eq!(fields["totalCount"], 101);
    assert_eq!(fields["fileCount"], 51);
    assert_eq!(fields["limitReached"], true);
    let text = cut.content[0]["text"].as_str().unwrap();
    assert!(
        text.contains(" of 51 files shown; the output budget"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn count_keeps_the_line_unit_for_spans_late_nul_and_inverted_cuts() {
    // 1. 두 줄에 걸친 일치는 두 줄 (rg -c -U 는 일치 수인 1)
    let dir = output_mode_dir("rust-fs-mcp-mode-units");
    let spans = json!({ "outputMode": "count", "multiline": true });
    let (text, fields) = search_mode(&dir, r"plain\r\nneedle", spans);
    assert_eq!(text, "./a.txt:2");
    assert_eq!(fields["totalCount"], 2);
    let lines = json!({ "multiline": true, "contextLines": 0 });
    let (_, fields) = search_mode(&dir, r"plain\r\nneedle", lines);
    assert_eq!(fields["totalCount"], 2);

    // 2. 첫 매치 뒤의 NUL 은 결과를 지우지 않음
    let mut bytes = b"tail\n".repeat(20_000);
    bytes.extend_from_slice(b"\0tail\n");
    std::fs::write(dir.join("late.txt"), bytes).unwrap();
    let (text, _) = search_mode(&dir, "tail", json!({ "outputMode": "files_with_matches" }));
    assert!(text.ends_with("./late.txt"), "{text}");
    std::fs::remove_file(dir.join("late.txt")).unwrap();

    // 3. 제외 검색도 상한 뒤까지 셈
    let capped = json!({ "invertMatch": true, "maxResults": 1 });
    let (text, fields) = search_mode(&dir, "needle", capped);
    assert!(
        text.starts_with("[1 of 3 matching lines shown; raise maxResults"),
        "{text}"
    );
    assert!(text.ends_with("./a.txt\n2:plain"), "{text}");
    assert_eq!(fields["totalCount"], 3);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn shared_budget_cuts_file_rows_by_their_own_unit() {
    let dir = temp_dir("rust-fs-mcp-mode-share");
    for index in 0..400 {
        let name = format!("{}-{index:03}.txt", "long-name".repeat(5));
        std::fs::write(dir.join(name), "needle\nneedle\n").unwrap();
    }
    let path = dir.display().to_string().replace('\\', "/");
    let items = ["count", "files_with_matches"]
        .map(|mode| json!({ "path": path, "pattern": "needle", "outputMode": mode }));
    let mut results = run_batch_parallel(&items, SEARCH_PLAN, regex_item);
    share_output(&items, &mut results, 10_000);
    for item in &results {
        let text = item.result.content[0]["text"].as_str().unwrap();
        let shown = text.lines().count() - 1;
        assert!(shown > 50 && text.len() <= 5_000, "{text}");
        let note = format!("[{shown} of 400 files shown; the items share");
        assert!(text.starts_with(&note), "{text}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn word_match_treats_wrapper_only_valid_pattern_as_syntax_error() {
    let dir = temp_dir("rust-fs-mcp-word-unbalanced");
    std::fs::write(
        dir.join("a.txt"),
        "lit a)|(b end\nonly a here\nonly b here\n",
    )
    .unwrap();
    let path = dir.display().to_string();

    // 래퍼 없이도 동일한 리터럴 폴백
    let response = dispatch_search(
        json!({ "path": path, "pattern": "a)|(b", "wordMatch": true, "contextLines": 0 }),
    );
    assert_eq!(dispatch_status(&response), "success", "{response}");
    let text = dispatch_text(&response);
    assert!(text.contains("1:lit a)|(b end"), "{text}");
    assert!(!text.contains("only a here"), "{text}");
    assert!(!text.contains("only b here"), "{text}");
    let backend = dispatch_backend(&response);
    assert!(backend.contains("literal fallback"), "{backend}");
    assert!(backend.contains("unopened group"), "{backend}");

    // backtracking 경로도 패턴 단독 판정 (문법 오류 literal 폴백)
    for pattern in [r"(?<=x)a)|(b", r"(a)\1)|(b"] {
        let plain = dispatch_search(json!({ "path": path, "pattern": pattern }));
        let worded =
            dispatch_search(json!({ "path": path, "pattern": pattern, "wordMatch": true }));
        assert_eq!(dispatch_status(&plain), "success", "{plain}");
        assert_eq!(dispatch_status(&worded), "success", "{worded}");
        assert_eq!(dispatch_text(&plain), dispatch_text(&worded));
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn word_match_closes_extended_mode_comment_before_wrapper() {
    let dir = temp_dir("rust-fs-mcp-word-xcomment");
    std::fs::write(dir.join("a.txt"), "foo bar\nfood\n x foo\n x food\n").unwrap();
    let path = dir.display().to_string();

    let linear = dispatch_search(
        json!({ "path": path, "pattern": "(?x)foo # note", "wordMatch": true, "contextLines": 0 }),
    );
    assert_eq!(dispatch_status(&linear), "success", "{linear}");
    let text = dispatch_text(&linear);
    assert!(text.contains("1:foo bar"), "{text}");
    assert!(text.contains("3: x foo"), "{text}");
    assert!(!text.contains("food"), "{text}");
    assert_eq!(dispatch_backend(&linear), "native-grep");

    let fancy = dispatch_search(json!({
        "path": path,
        "pattern": r"(?x)(?<=x\s)foo # note",
        "wordMatch": true,
        "contextLines": 0
    }));
    assert_eq!(dispatch_status(&fancy), "success", "{fancy}");
    let text = dispatch_text(&fancy);
    assert!(text.contains("3: x foo"), "{text}");
    assert!(!text.contains("1:foo bar"), "{text}");
    assert!(!text.contains("food"), "{text}");
    assert!(dispatch_backend(&fancy).contains("fancy"), "{fancy}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn unrepresentable_timeout_means_no_deadline() {
    let dir = temp_dir("rust-fs-mcp-timeout-max");
    std::fs::write(dir.join("a.txt"), "needle\n").unwrap();

    let response = dispatch_search(json!({
        "path": dir.display().to_string(),
        "pattern": "needle",
        "timeout_ms": u64::MAX,
        "contextLines": 0
    }));
    assert_eq!(dispatch_status(&response), "success", "{response}");
    assert!(dispatch_text(&response).contains("1:needle"), "{response}");

    std::fs::remove_dir_all(&dir).unwrap();
}

// fast line path·강제 slow path 출력 비교
fn compare_line_paths(item: &Value, expects_fast: bool) -> usize {
    let mut prepared = prepare_search(item, max_output_bytes() * 4 / 5)
        .unwrap()
        .unwrap();
    let SearchMatcher::Linear(adapter) = &prepared.matcher else {
        panic!("{item}: fancy matcher");
    };
    assert_eq!(adapter.line_bound, expects_fast, "{item}");
    let mut slow_adapter = adapter.clone();
    slow_adapter.line_bound = false;
    let outline = |search: Result<Option<SearchSession>, String>| {
        search.map(|session| {
            let session = session.unwrap();
            (
                session.lines,
                session.backend,
                session.partial,
                session.timed_out,
                session.limit_reached,
            )
        })
    };
    let fast = outline(finish_search(&prepared));
    prepared.matcher = SearchMatcher::Linear(slow_adapter);
    let slow = outline(finish_search(&prepared));
    assert_eq!(fast, slow, "{item}");
    fast.map_or(0, |(lines, ..)| lines.len())
}

#[test]
fn fast_line_path_output_equals_slow_path_output() {
    let dir = temp_dir("rust-fs-mcp-linepath");
    let lf = "needle at start\nends with needle\n\nfoo then bar\nbar then foo\n  indented word here\nWORD upper Needle\n한글 needle 줄\nnumbers 12345 end\ntrailing space  \nswordfish\n\nlast needle\n";
    let crlf = lf.replace('\n', "\r\n");
    let long = format!(
        "{}needle{}\nshort needle\n{}\n",
        "a".repeat(70_000),
        "b".repeat(70_000),
        "c".repeat(150_000)
    );
    let many: String = (1..=9_000)
        .map(|index| {
            if index % 97 == 0 {
                format!("row {index} needle word\r\n")
            } else {
                format!("row {index} filler\n")
            }
        })
        .collect();
    // EUC-KR 줄·줄 시작 비UTF-8 바이트
    let mut legacy = vec![0xC7, 0xD1, 0xB1, 0xDB];
    legacy.extend_from_slice(b" needle\r\n\xB0\xA1 foo word\n\xB0 foo\nword\xB0\n\xB0\xA1\r\n");
    let fixtures: [(&str, &[u8]); 10] = [
        ("lf.txt", lf.as_bytes()),
        ("crlf.txt", crlf.as_bytes()),
        ("lf-notail.txt", lf.trim_end().as_bytes()),
        ("crlf-notail.txt", crlf.trim_end().as_bytes()),
        ("cr-tail.txt", b"needle\r\nfoo word\r"),
        (
            "mixed.txt",
            b"needle\r\r\nfoo\rbar needle\n\r\nword\n\rneedle\r\n",
        ),
        ("long.txt", long.as_bytes()),
        ("many.txt", many.as_bytes()),
        ("legacy.txt", &legacy),
        ("binary.bin", b"needle before\nword\n\0needle after\n"),
    ];
    for (name, body) in fixtures {
        std::fs::write(dir.join(name), body).unwrap();
    }

    let cases = [
        (json!({ "pattern": "needle" }), true),
        (json!({ "pattern": "Needle" }), true),
        (json!({ "pattern": "foo|bar" }), true),
        (json!({ "pattern": "foo.*bar" }), true),
        (json!({ "pattern": "^needle" }), true),
        (json!({ "pattern": "needle$" }), true),
        (json!({ "pattern": "^$" }), true),
        (json!({ "pattern": "^" }), true),
        (json!({ "pattern": "$" }), true),
        (json!({ "pattern": "x*" }), true),
        (json!({ "pattern": r"\bword\b" }), true),
        (json!({ "pattern": r"\b{start}need" }), true),
        (json!({ "pattern": r"\w+" }), true),
        (json!({ "pattern": r"^\w+$" }), true),
        (json!({ "pattern": r"\d+" }), true),
        (json!({ "pattern": "한글" }), true),
        (json!({ "pattern": "NEEDLE", "ignoreCase": true }), true),
        (json!({ "pattern": "word", "wordMatch": true }), true),
        (json!({ "pattern": "12345 end", "literal": true }), true),
        (json!({ "pattern": "needle", "maxResults": 3 }), true),
        (json!({ "pattern": r"\r" }), true),
        (json!({ "pattern": r"\r?$" }), true),
        (json!({ "pattern": r"^\r?$" }), true),
        (json!({ "pattern": r"needle\r$" }), true),
        (json!({ "pattern": r"needle[^\r\n]*" }), true),
        (json!({ "pattern": r"[^\r\n]+$" }), true),
        (json!({ "pattern": r"\s+$" }), false),
        (json!({ "pattern": r"needle\s" }), false),
        (json!({ "pattern": "[^a-z]" }), false),
        (json!({ "pattern": r"\Bord" }), false),
        (json!({ "pattern": r"[a-z]+ed\b" }), false),
        (json!({ "pattern": r"(?-u:[a-z]+ed\b)" }), true),
        (json!({ "pattern": r"\b{start-half}need" }), false),
        (json!({ "pattern": r"\Aneedle" }), false),
        (json!({ "pattern": r"needle\z" }), false),
        (json!({ "pattern": "(?-m)^needle" }), false),
        (json!({ "pattern": "(?-R)needle$" }), false),
        (json!({ "pattern": "(?s)foo.bar" }), false),
        (json!({ "pattern": r"[\s\r]$" }), false),
        (json!({ "pattern": r"[^\r]$" }), false),
        (json!({ "pattern": r"needle\n?" }), false),
        (json!({ "pattern": "needle", "multiline": true }), false),
    ];
    let mut total = 0;
    for (case, expects_fast) in cases {
        for context in [0, 2] {
            let mut item = case.clone();
            item["path"] = json!(dir.display().to_string());
            item["contextLines"] = json!(context);
            total += compare_line_paths(&item, expects_fast);
        }
    }
    assert!(total > 1_000, "{total}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn crlf_anchors_match_line_edges_like_lf() {
    let dir = temp_dir("rust-fs-mcp-crlf-anchor");
    let lf = "on\noff\n\nlast off\n";
    std::fs::write(dir.join("lf.txt"), lf).unwrap();
    std::fs::write(dir.join("crlf.txt"), lf.replace('\n', "\r\n")).unwrap();
    let search = |name: &str, pattern: &str, multiline: bool| {
        let result = regex_item(&json!({
            "path": dir.join(name).display().to_string(),
            "pattern": pattern,
            "multiline": multiline,
            "contextLines": 0
        }));
        assert!(!result.is_error, "{name} {pattern}: {result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        // 파일 하나는 헤딩 없이 매치 줄만
        text.lines().map(str::to_string).collect::<Vec<_>>()
    };

    for name in ["lf.txt", "crlf.txt"] {
        for multiline in [false, true] {
            assert_eq!(
                search(name, "off$", multiline),
                ["2:off", "4:last off"],
                "{name}"
            );
            assert_eq!(search(name, "^off", multiline), ["2:off"], "{name}");
            assert_eq!(search(name, "^$", multiline), ["3:"], "{name}");
        }
        // `.` CR 제외
        assert_eq!(search(name, "^..$", false), ["1:on"], "{name}");
        assert!(search(name, "off.", false).is_empty(), "{name}");
        assert_eq!(search(name, r"^\s*$", false), ["3:"], "{name}");
        // backtracking 엔진 동일 앵커
        assert_eq!(
            search(name, "(?<=l)ast off$", false),
            ["4:last off"],
            "{name}"
        );
        assert_eq!(
            search(name, "(?<=o)n$|^(?=l)", false),
            ["1:on", "4:last off"]
        );
        // 종결 CR은 직접 적은 패턴에만 노출
        let ends = if name == "crlf.txt" { 4 } else { 0 };
        assert_eq!(search(name, r"\r", false).len(), ends, "{name}");
    }
    assert_eq!(
        search("crlf.txt", r"off\r\n", true),
        ["2:off", "4:last off"]
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn file_root_output_equals_directory_walk_output() {
    let dir = temp_dir("rust-fs-mcp-fileroot");
    let mut wide = vec![0xFF, 0xFE];
    wide.extend(
        "needle 한글\r\nnext needle\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes),
    );
    let fixtures: [(&str, &[u8]); 5] = [
        (
            "plain.txt",
            b"ctx one\nneedle two\nctx three\nneedle four\n",
        ),
        (
            "legacy.txt",
            &[
                0xC7, 0xD1, 0xB1, 0xDB, b' ', b'n', b'e', b'e', b'd', b'l', b'e', b'\n',
            ],
        ),
        ("binary.bin", b"needle head\n\0needle tail\n"),
        ("wide.txt", &wide),
        ("empty.txt", b""),
    ];
    for (name, body) in fixtures {
        std::fs::write(dir.join(name), body).unwrap();
    }

    let variants = [
        json!({ "pattern": "needle" }),
        json!({ "pattern": "needle", "contextLines": 0 }),
        json!({ "pattern": "needle", "maxResults": 1 }),
        json!({ "pattern": "needle", "encoding": "euc-kr" }),
        json!({ "pattern": "needle", "multiline": true }),
        json!({ "pattern": "needle", "timeout_ms": 0 }),
        json!({ "pattern": "(?<=need)le" }),
        json!({ "pattern": "absent" }),
    ];
    let mut matched = 0;
    for (name, _) in fixtures {
        for variant in &variants {
            let mut file_item = variant.clone();
            file_item["path"] = json!(dir.join(name).display().to_string());
            let mut walk_item = variant.clone();
            walk_item["path"] = json!(dir.display().to_string());
            walk_item["filePattern"] = json!(name);
            let direct = regex_item(&file_item);
            let walked = regex_item(&walk_item);
            // 단일 파일 오류는 path, filePattern 조언 제외
            let cause = |result: &RawResult| {
                let text = result.content[0]["text"].as_str().unwrap_or_default();
                text.split("; narrow ")
                    .next()
                    .unwrap_or_default()
                    .to_string()
            };
            // 헤딩은 폴더 검색에만 있음
            let unheaded = cause(&walked).replace(&format!("./{name}\n"), "");
            assert_eq!(cause(&direct), unheaded, "{name} {variant}");
            assert_eq!(direct.structured, walked.structured, "{name} {variant}");
            assert_eq!(direct.is_error, walked.is_error, "{name} {variant}");
            assert_eq!(direct.meta, walked.meta, "{name} {variant}");
            let text = direct.content[0]["text"].as_str().unwrap_or_default();
            matched += usize::from(text.contains("needle") && !direct.is_error);
        }
    }
    assert!(matched >= 15, "{matched}");

    // 파일 루트에서도 filePattern 검증 유지
    let invalid = handle_search_file_contents(&json!({ "items": [{
        "path": dir.join("plain.txt").display().to_string(),
        "pattern": "needle",
        "filePattern": "{"
    }] }));
    assert!(invalid.is_error, "{invalid:?}");
    let text = invalid.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("Invalid filePattern glob"), "{text}");

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn default_excludes_skip_only_directories_by_exact_name() {
    let dir = temp_dir("rust-fs-mcp-heavy-names");
    for relative in [
        "src/app.js",
        "node_modules/pkg/dep.js",
        "pkg/target/out.txt",
        "pkg/target/deep/inner.txt",
        "other/Target/upper.txt",
        "docs/target",
        ".git/config",
        ".hidden/dot.txt",
    ] {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "needle\n").unwrap();
    }
    let named_file = format!("docs{}target", std::path::MAIN_SEPARATOR);
    let search = |root: &std::path::Path, extra: Value| {
        let mut item = extra;
        item["path"] = json!(root.display().to_string());
        item["pattern"] = json!("needle");
        item["contextLines"] = json!(0);
        let result = handle_search_file_contents(&json!({ "items": [item] }));
        assert!(!result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        [
            "app.js",
            "dep.js",
            "out.txt",
            "inner.txt",
            "upper.txt",
            named_file.as_str(),
            "config",
            "dot.txt",
        ]
        .into_iter()
        .filter(|name| text.contains(name))
        .collect::<Vec<_>>()
    };

    assert_eq!(
        search(&dir, json!({})),
        ["app.js", "upper.txt", named_file.as_str()]
    );
    assert_eq!(
        search(&dir, json!({ "includeHidden": true })),
        ["app.js", "upper.txt", named_file.as_str(), "dot.txt"]
    );
    assert_eq!(
        search(&dir, json!({ "noDefaultExcludes": true })),
        [
            "app.js",
            "dep.js",
            "out.txt",
            "inner.txt",
            "upper.txt",
            named_file.as_str()
        ]
    );
    assert_eq!(
        search(
            &dir,
            json!({ "includeHidden": true, "noDefaultExcludes": true })
        )
        .len(),
        8
    );
    assert_eq!(search(&dir, json!({ "filePattern": "*.js" })), ["app.js"]);
    // 제외 디렉터리 내부 루트는 그대로 검색
    assert_eq!(search(&dir.join("node_modules"), json!({})), ["dep.js"]);
    assert_eq!(
        search(&dir.join("pkg").join("target"), json!({})),
        ["out.txt", "inner.txt"]
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn capped_tree_search_keeps_the_first_matches_in_path_order() {
    let dir = temp_dir("rust-fs-mcp-stable-cap");
    // 형제 이름이 디렉터리와 접두를 공유하는 경로순 경계 포함
    for index in 0..600 {
        let folder = dir.join(["a", "a.b", "a-b", "z"][index % 4]);
        std::fs::create_dir_all(&folder).unwrap();
        let body = "needle one\nfiller\nneedle two\n".repeat(1 + index % 5);
        std::fs::write(folder.join(format!("f{index}.txt")), body).unwrap();
        if index % 50 == 0 {
            std::fs::write(dir.join(format!("a{index}.txt")), "needle\n").unwrap();
        }
    }
    let whole = |item: &Value, byte_budget: usize| search_item(item, byte_budget, false);
    let text_of = |result: &RawResult| {
        result.content[0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    for (extra, byte_budget) in [
        (json!({ "maxResults": 1 }), usize::MAX),
        (json!({ "maxResults": 38, "contextLines": 1 }), usize::MAX),
        (json!({ "contextLines": 2 }), 5_000),
        (json!({ "maxResults": 37 }), usize::MAX),
        (json!({ "maxResults": 900 }), usize::MAX),
        (json!({}), 5_000),
        (json!({ "maxResults": 60 }), 5_000),
    ] {
        let mut item = extra;
        item["path"] = json!(dir.display().to_string());
        item["pattern"] = json!("needle");
        if item.get("contextLines").is_none() {
            item["contextLines"] = json!(0);
        }
        let first = whole(&item, byte_budget);
        assert!(!first.is_error, "{first:?}");
        for round in 0..40 {
            let again = whole(&item, byte_budget);
            assert_eq!(again.content, first.content, "{item} round {round}");
            assert_eq!(again.structured, first.structured, "{item} round {round}");
        }
        // 상한 없는 결과의 앞부분
        assert_eq!(first.structured.as_ref().unwrap()["limitReached"], true);
        item["maxResults"] = json!(1_000_000);
        let all = text_of(&whole(&item, usize::MAX));
        let capped = text_of(&first);
        let (note, body) = capped.split_once('\n').unwrap();
        assert!(note.contains(" matching lines shown"), "{note}");
        assert!(all.starts_with(body), "{item}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn listed_files_equal_the_ignore_crate_walk() {
    let base = temp_dir("rust-fs-mcp-ignore-parity");
    for (relative, body) in [
        // 저장소 밖 규칙은 무효
        (".gitignore", "outside.txt\n"),
        ("repo/.git/HEAD", "x\n"),
        (
            "repo/.gitignore",
            "*.log\n/root/anchored.txt\nskipped/\n!keep.log\n[bad\n",
        ),
        (
            "repo/root/.gitignore",
            "*.tmp\n!important.tmp\nsub/only.txt\n",
        ),
        ("repo/root/a.txt", "x\n"),
        ("repo/root/outside.txt", "x\n"),
        ("repo/root/a.log", "x\n"),
        ("repo/root/keep.log", "x\n"),
        ("repo/root/a.tmp", "x\n"),
        ("repo/root/important.tmp", "x\n"),
        ("repo/root/anchored.txt", "x\n"),
        ("repo/root/skipped/in.txt", "x\n"),
        ("repo/root/sub/only.txt", "x\n"),
        ("repo/root/sub/.gitignore", "!a.log\n"),
        ("repo/root/sub/a.log", "x\n"),
        ("repo/root/sub/b.log", "x\n"),
        ("repo/root/sub/deep/a.log", "x\n"),
        ("repo/root/sub/.dot/in.txt", "x\n"),
        ("repo/root/nested/.git/HEAD", "x\n"),
        ("repo/root/nested/own.log", "x\n"),
        ("repo/root/nested/more/own.tmp", "x\n"),
        ("repo/root/jj/.jj/state", "x\n"),
        ("repo/root/jj/own.log", "x\n"),
        ("repo/root/node_modules/dep.js", "x\n"),
        ("repo/root/target/out.txt", "x\n"),
        ("repo/root/.hidden.txt", "x\n"),
        ("plain/.gitignore", "*.txt\n"),
        ("plain/kept.txt", "x\n"),
    ] {
        let path = base.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
    let mut listed = 0;
    for root in [
        "",
        "repo",
        "repo/root",
        "repo/root/sub",
        "repo/root/skipped",
        "plain",
    ] {
        for globs in [
            "",
            "*.txt",
            "!*.log",
            "sub/**",
            "!sub|!*.tmp",
            ".git/**",
            "*.log|.*",
        ] {
            for flags in 0..8 {
                let [hidden, respect, heavy] = [1, 2, 4].map(|bit| flags & bit != 0);
                let root = base.join(root);
                let item = json!({
                    "path": root.display().to_string(),
                    "pattern": "^",
                    "maxResults": 1_000_000,
                    "contextLines": 0,
                    "filePattern": globs,
                    "includeHidden": hidden,
                    "respectGitignore": respect,
                    "noDefaultExcludes": heavy
                });
                let spec = prepare_search(&item, usize::MAX).unwrap().unwrap().spec;
                let mut overrides = ignore::overrides::OverrideBuilder::new(&spec.root);
                for glob in &spec.file_globs {
                    overrides.add(glob).unwrap();
                }
                let mut builder = walk::ignore_walk_builder(&spec.root, hidden, respect);
                builder.overrides(overrides.build().unwrap());
                if !heavy {
                    builder.filter_entry(move |entry| {
                        let name = entry.file_name();
                        let heavy = name == "node_modules"
                            || name == "target"
                            || (hidden && name == ".git");
                        !(heavy && entry.file_type().is_some_and(|kind| kind.is_dir()))
                    });
                }
                let mut expected: Vec<std::path::PathBuf> = builder
                    .build()
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
                    .map(ignore::DirEntry::into_path)
                    .collect();
                expected.sort();
                let prepared = prepare_search(&item, usize::MAX).unwrap().unwrap();
                let search = finish_search(&prepared).unwrap().unwrap();
                let found: Vec<std::path::PathBuf> = search
                    .lines
                    .iter()
                    .filter(|line| !line.starts_with(|first: char| first.is_ascii_digit()))
                    .map(|heading| spec.root.join(heading))
                    .collect();
                assert_eq!(found, expected, "{item}");
                listed += found.len();
            }
        }
    }
    assert!(listed > 1_000, "{listed}");

    std::fs::remove_dir_all(&base).unwrap();
}

#[test]
fn cancelled_tree_search_stops_every_worker() {
    use crate::core::cancel::enter_cancel_scope;
    let dir = temp_dir("rust-fs-mcp-cancel-tree");
    for index in 0..300 {
        std::fs::write(dir.join(format!("f{index}.txt")), "needle\n").unwrap();
    }
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let scope = enter_cancel_scope(Some(flag));
    let result = regex_item(&json!({ "path": dir.display().to_string(), "pattern": "needle" }));
    drop(scope);
    assert_eq!(result.structured.unwrap()["totalCount"], 0);

    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
#[test]
fn capped_search_flags_only_unreadable_files_before_the_cap() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("rust-fs-mcp-stable-partial");
    for index in 0..400 {
        std::fs::write(dir.join(format!("f{index:03}.txt")), "needle\n").unwrap();
    }
    let lock = |name: &str| {
        let path = dir.join(name);
        std::fs::write(&path, "needle\n").unwrap();
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    };
    let search = |max: usize| {
        let result = regex_item(&json!({
            "path": dir.display().to_string(),
            "pattern": "needle",
            "maxResults": max,
            "contextLines": 0
        }));
        assert!(!result.is_error, "{result:?}");
        result.structured.unwrap()["partial"] == true
    };

    let late = lock("f100-locked.txt");
    for _ in 0..40 {
        assert!(!search(90));
    }
    assert!(search(300));
    assert!(search(100_000));
    let early = lock("a-locked.txt");
    for _ in 0..40 {
        assert!(search(90));
    }

    drop((late, early));
    std::fs::remove_dir_all(&dir).unwrap();
}

// 검색 결과 본문 (경로는 / 로 통일)
fn note_search(dir: &std::path::Path, extra: Value) -> (bool, String) {
    let mut item = extra;
    item["path"] = json!(dir.display().to_string());
    item["contextLines"] = json!(0);
    let result = regex_item(&item);
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    (result.is_error, text.replace('\\', "/"))
}
fn write_tree(dir: &std::path::Path, files: &[(&str, &[u8])]) {
    for (relative, body) in files {
        let path = dir.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}
const EUC_KR_HANGUL: &[u8] = &[0xC7, 0xD1, 0xB1, 0xDB];

#[test]
fn literal_fallback_is_named_in_the_text() {
    let dir = temp_dir("rust-fs-mcp-note-fallback");
    write_tree(&dir, &[("a.txt", b"foo\nbar\n(foo|bar\n")]);
    let (_, text) = note_search(&dir, json!({ "pattern": "(foo|bar" }));
    assert!(
        text.starts_with("[invalid regex (unclosed group); searched as literal text]\n"),
        "{text}"
    );
    assert!(text.ends_with("3:(foo|bar"), "{text}");
    let (_, text) = note_search(&dir, json!({ "pattern": "(?<=x)a)|(b" }));
    assert!(text.contains("searched as literal text]"), "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn newline_pattern_without_multiline_is_an_error_not_zero() {
    let dir = temp_dir("rust-fs-mcp-note-newline");
    write_tree(&dir, &[("a.txt", b"foo\nbar\nbaz C:\\new\n")]);
    for item in [
        json!({ "pattern": r"foo\nbar" }),
        json!({ "pattern": "foo\nbar" }),
        json!({ "pattern": "foo\nbar", "literal": true }),
        json!({ "pattern": r"(foo\n)+bar" }),
        json!({ "pattern": r"foo\r?\x0abar" }),
    ] {
        let (is_error, text) = note_search(&dir, item.clone());
        assert!(is_error, "{item}: {text}");
        assert!(text.contains("multiline: true"), "{item}: {text}");
        let mut item = item;
        item["multiline"] = json!(true);
        let (is_error, text) = note_search(&dir, item);
        assert!(!is_error && text.ends_with("1:foo\n2:bar"), "{text}");
    }
    // 줄바꿈 없는 갈래는 검색 유지
    for pattern in [r"baz|foo\nbar", r"baz(\nqux)?", r"baz(?! \n)"] {
        let (is_error, text) = note_search(&dir, json!({ "pattern": pattern }));
        assert!(!is_error, "{text}");
        assert!(text.starts_with("[/n in the pattern never"), "{text}");
        assert!(text.contains("3:baz"), "{text}");
    }
    // 줄바꿈이 아닌 표기
    for pattern in [r"C:\\new", r"C:[^\n]new", "(?x) baz\n \\s # note\n"] {
        let (is_error, text) = note_search(&dir, json!({ "pattern": pattern }));
        assert!(!is_error, "{pattern}: {text}");
        assert!(!text.contains('['), "{pattern}: {text}");
        assert!(text.contains("3:baz"), "{pattern}: {text}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn korean_patterns_match_euc_kr_lines() {
    let dir = temp_dir("rust-fs-mcp-note-korean");
    let line = [EUC_KR_HANGUL, b" legacy\n"].concat();
    let late = [
        b"plain ascii line\n".repeat(9_000).as_slice(),
        line.as_slice(),
    ]
    .concat();
    let mixed = ["한글 utf8\n".as_bytes(), line.as_slice()].concat();
    let open_ended = [b"x".repeat(70_000).as_slice(), EUC_KR_HANGUL].concat();
    let utf16: Vec<u8> = [0xFF, 0xFE]
        .into_iter()
        .chain(
            "머리\n한글 wide\n"
                .encode_utf16()
                .flat_map(u16::to_le_bytes),
        )
        .collect();
    write_tree(
        &dir,
        &[
            ("late.txt", late.as_slice()),
            ("legacy.txt", line.as_slice()),
            ("mixed.txt", mixed.as_slice()),
            ("open.txt", open_ended.as_slice()),
            ("utf16.txt", utf16.as_slice()),
        ],
    );
    for (pattern, multiline) in [("한글", false), ("한글", true), (r"\p{Hangul}글", false)] {
        let (_, text) = note_search(&dir, json!({ "pattern": pattern, "multiline": multiline }));
        for row in [
            "9001:한글 legacy",
            "legacy.txt\n1:한글 legacy",
            "1:한글 utf8\n2:한글 legacy",
            "한글 [line clipped: 70002 chars]",
            "2:한글 wide",
        ] {
            assert!(text.contains(row), "{pattern} {multiline} {row}: {text}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn symbol_and_hanja_lines_follow_the_file_encoding() {
    let dir = temp_dir("rust-fs-mcp-note-ruler");
    let ruler = format!("/* {} */", "─".repeat(25));
    let source = format!("{ruler}\n// 주문 목록 조회 화면\n// 大韓民國 needle\n{ruler}\n");
    let gap = format!("{ruler}\n// 주문 목록\n\0\0\0\0needle\n{ruler}\n");
    write_tree(
        &dir,
        &[
            ("gap.c", &encoding_rs::EUC_KR.encode(&gap).0),
            ("latin.txt", b"caf\xE9\xE9 needle\n"),
            ("legacy.c", &encoding_rs::EUC_KR.encode(&source).0),
        ],
    );
    let around = regex_item(&json!({
        "path": dir.display().to_string(), "pattern": "needle", "contextLines": 1
    }));
    let text = around.content[0]["text"].as_str().unwrap();
    assert_eq!(
        text.replace('\\', "/"),
        format!(
            "./gap.c\n2-// 주문 목록\n3: needle\n4-{ruler}\n./latin.txt\n1:caf\u{FFFD}\u{FFFD} needle\n./legacy.c\n2-// 주문 목록 조회 화면\n3:// 大韓民國 needle\n4-{ruler}"
        )
    );
    // 화면에 보이는 기호와 한자로도 검색
    for multiline in [false, true] {
        let item = json!({ "pattern": "大韓|─{25}", "multiline": multiline });
        assert_eq!(
            note_search(&dir, item).1,
            format!(
                "./gap.c\n1:{ruler}\n4:{ruler}\n./legacy.c\n1:{ruler}\n3:// 大韓民國 needle\n4:{ruler}"
            ),
            "{multiline}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn korean_utf8_text_survives_every_chunk_offset() {
    let dir = temp_dir("rust-fs-mcp-note-chunk");
    for shift in 0..6 {
        let body = format!("{}\n", "가".repeat(30)).repeat(3_000);
        let body = format!("{}\n{body}끝말\n", "x".repeat(shift));
        std::fs::write(dir.join(format!("f{shift}.txt")), body).unwrap();
    }
    let (_, text) = note_search(&dir, json!({ "pattern": "끝말" }));
    assert_eq!(text.matches("3002:끝말").count(), 6, "{text}");
    let (_, text) = note_search(&dir, json!({ "pattern": "^가{30}$", "maxResults": 18_000 }));
    assert!(!text.contains('\u{FFFD}'));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn zero_matches_name_where_the_skipped_text_is() {
    let dir = temp_dir("rust-fs-mcp-note-look");
    write_tree(
        &dir,
        &[
            (".git/HEAD", b"needle\n"),
            (".gitignore", b"/target\nlogs/\n"),
            ("src/a.rs", b"hay\n"),
            ("node_modules/pkg/dep.js", b"needle\nneedle\n"),
            ("node_modules/pkg/.cache/x.js", b"needle\n"),
            ("target/out.txt", b"needle\n"),
            ("logs/run.log", b"needle\n"),
            (".env", b"needle\n"),
        ],
    );
    let (is_error, text) = note_search(&dir, json!({ "pattern": "needle" }));
    assert!(!is_error, "{text}");
    assert_eq!(
        text,
        "[0 matches here, but 1 in .env (includeHidden: true); 1 in logs (respectGitignore: false); 2 in node_modules (noDefaultExcludes: true); 1 in target (noDefaultExcludes: true, respectGitignore: false)]"
    );
    // 안내한 옵션으로 실제 검색
    let (_, text) = note_search(
        &dir,
        json!({ "pattern": "needle", "noDefaultExcludes": true }),
    );
    assert!(text.contains("dep.js\n1:needle\n2:needle"), "{text}");
    let (_, text) = note_search(
        &dir,
        json!({ "pattern": "needle", "noDefaultExcludes": true, "respectGitignore": false }),
    );
    assert!(text.contains("out.txt\n1:needle"), "{text}");
    // 어디에도 없는 글자
    let (_, text) = note_search(&dir, json!({ "pattern": "absent_everywhere" }));
    assert_eq!(
        text,
        "[0 matches, also none in the skipped .env, .gitignore, logs, node_modules, target]"
    );
    // filePattern이 제외 폴더를 직접 가리킴 (직접 지정한 hidden 폴더 포함)
    let mut named = json!({ "pattern": "needle", "filePattern": "node_modules/**" });
    let (_, text) = note_search(&dir, named.clone());
    assert!(
        text.contains("3 in node_modules (noDefaultExcludes: true)"),
        "{text}"
    );
    named["noDefaultExcludes"] = json!(true);
    let (_, text) = note_search(&dir, named);
    assert_eq!(text.matches(":needle").count(), 3, "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_look_cut_short_says_which_folders_it_did_not_finish() {
    let dir = temp_dir("rust-fs-mcp-note-cut");
    let many = b"needle\n".repeat(60);
    write_tree(
        &dir,
        &[
            ("a.txt", b"hay\n"),
            (".env", b"hay\n"),
            ("node_modules/x/a.js", many.as_slice()),
            ("node_modules/y/b.js", b"needle\n"),
        ],
    );
    let (_, text) = note_search(&dir, json!({ "pattern": "needle" }));
    assert_eq!(
        text,
        "[0 matches here, but at least 50 in node_modules (noDefaultExcludes: true)]"
    );
    let group = |name: &str, opens: Opens, complete: bool| SkipGroup {
        reason: SkipReason::Filtered(opens),
        count: 1,
        names: vec![name.to_string()],
        found: 0,
        found_in: Vec::new(),
        complete,
    };
    let hidden = Opens {
        hidden: true,
        ..Opens::default()
    };
    let heavy = Opens {
        default_excludes: true,
        ..Opens::default()
    };
    let skips = [
        group(".env", hidden, true),
        group("node_modules", heavy, false),
    ];
    assert_eq!(
        describe_skips(&skips, Vec::new(), true, (0, 0)).unwrap(),
        "[0 matches, also none in the skipped .env. not searched: node_modules (noDefaultExcludes: true)]"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn matches_keep_one_line_for_what_was_not_searched() {
    let dir = temp_dir("rust-fs-mcp-note-skips");
    let wide: Vec<u8> = "needle wide\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    write_tree(&dir, &[("a.txt", b"needle\n"), ("wide.txt", &wide)]);
    let clean = "./a.txt\n1:needle\n./wide.txt\n1:needle wide";
    assert_eq!(note_search(&dir, json!({ "pattern": "needle" })).1, clean);
    // hidden 제외는 결과가 있으면 알리지 않음
    write_tree(&dir, &[(".env", b"needle\n")]);
    assert_eq!(note_search(&dir, json!({ "pattern": "needle" })).1, clean);

    let late_nul = [
        b"needle\n".as_slice(),
        &b"text\n".repeat(4_000),
        &b"\0\x01\x02\x03".repeat(100),
        b"needle\n",
    ]
    .concat();
    write_tree(
        &dir,
        &[
            ("node_modules/dep.js", b"needle\n"),
            ("pic.png", b"\x89PNG\0\x01\x02needle\n"),
            ("log.txt", late_nul.as_slice()),
        ],
    );
    let (_, text) = note_search(&dir, json!({ "pattern": "needle" }));
    let note = "[not searched: node_modules (noDefaultExcludes: true); 1 binary file (pic.png); text after a NUL byte (log.txt)]\n";
    assert!(text.starts_with(note), "{text}");
    // 이진 파일이 검색 루트
    let (is_error, text) = note_search(&dir.join("pic.png"), json!({ "pattern": "needle" }));
    assert!(!is_error, "{text}");
    assert_eq!(text, "[not searched: 1 binary file (pic.png)]");
    std::fs::remove_dir_all(&dir).unwrap();
}

// 전원 차단 뒤 JSONL 로그에 남은 NUL 구간
#[test]
fn text_after_a_nul_gap_is_searched_with_its_line_numbers() {
    let dir = temp_dir("rust-fs-mcp-nul-gap");
    let row = "{\"display\":\"한글 줄\"}\n".repeat(700);
    // 사용자가 친 U+FFFD 와 제어 문자 하나는 글
    let after = "needle 한글\n{\"display\":\"현재 `\u{FFFD}` 처럼 \u{1}\"}\n";
    let late = [row.as_bytes(), &[0; 916], after.as_bytes()].concat();
    // 판정 폭보다 긴 줄 안에서 글자를 자른 NUL 구간
    let words = "한글 줄 ".repeat(9_000);
    let long = [
        words.as_bytes(),
        &"한".as_bytes()[..2],
        &[0; 500],
        words.as_bytes(),
        b"\nneedle\n",
    ]
    .concat();
    let wide = [row.as_bytes(), &[0; 200_000], b"needle\n"].concat();
    let korean = [EUC_KR_HANGUL, b" old\n\0\0\0needle ", EUC_KR_HANGUL, b"\n"].concat();
    write_tree(
        &dir,
        &[
            ("early.log", b"start line\n\0\0\0\0needle\n"),
            ("euc.log", &korean),
            ("late.jsonl", &late),
            ("long.jsonl", &long),
            ("wide.jsonl", &wide),
        ],
    );
    for multiline in [false, true] {
        let item = json!({ "pattern": "needle", "multiline": multiline });
        assert_eq!(
            note_search(&dir, item).1,
            "./early.log\n2: needle\n./euc.log\n2: needle 한글\n./late.jsonl\n701: needle 한글\n./long.jsonl\n2:needle\n./wide.jsonl\n701: needle",
            "{multiline}"
        );
    }
    let (_, text) = note_search(&dir, json!({ "pattern": "needle 한글" }));
    assert_eq!(text.matches(": needle 한글").count(), 2, "{text}");

    // 글자 사이마다 NUL 이거나 제어 문자가 많으면 이진
    std::fs::remove_file(dir.join("long.jsonl")).unwrap();
    let bytes: Vec<u8> = (0..=255).cycle().take(4_096).collect();
    // 짧은 글 머리 뒤로 줄 바꿈 없는 이진
    let packed: Vec<u8> = b"needle\n\0"
        .iter()
        .copied()
        .chain((0x80..=0xFF).cycle().take(70_000))
        .collect();
    write_tree(
        &dir,
        &[
            ("early.log", b"\0n\0e\0e\0d\0l\0e\0\0\0"),
            ("euc.log", b"needle\n\0\x01\x02\n"),
            (
                "late.jsonl",
                &[row.as_bytes(), &bytes, b"\nneedle\n"].concat(),
            ),
            ("wide.jsonl", &packed),
        ],
    );
    let (_, text) = note_search(&dir, json!({ "pattern": "needle" }));
    assert_eq!(
        text,
        "[not searched: 3 binary files (early.log, euc.log +1 more); text after a NUL byte (late.jsonl)]"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_late_nul_gap_in_euc_kr_text_is_found_by_its_raw_position() {
    let dir = temp_dir("rust-fs-mcp-nul-gap-late");
    let row = encoding_rs::EUC_KR.encode("한글로 쓴 기록 한 줄\n").0;
    let after = encoding_rs::EUC_KR.encode("찾을 줄 needle\n").0;
    let late = [&row.repeat(12_000), [0u8; 900].as_slice(), &after].concat();
    write_tree(&dir, &[("late.log", &late)]);
    for (pattern, multiline) in [("needle", false), ("찾을 줄", false), ("찾을 줄", true)] {
        let item = json!({ "pattern": pattern, "multiline": multiline });
        assert_eq!(
            note_search(&dir, item).1,
            "./late.log\n12001: 찾을 줄 needle",
            "{pattern} {multiline}"
        );
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(windows)]
#[test]
fn junctions_and_locked_files_are_named() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = temp_dir("rust-fs-mcp-note-locked");
    let outside = temp_dir("rust-fs-mcp-note-outside");
    write_tree(&outside, &[("deep.txt", b"needle\n")]);
    write_tree(&dir, &[("a.txt", b"hay\n"), ("locked.txt", b"needle\n")]);
    let linked = std::process::Command::new("cmd")
        .args(["/c", "mklink", "/J"])
        .arg(dir.join("linked"))
        .arg(&outside)
        .output()
        .unwrap();
    assert!(linked.status.success(), "{linked:?}");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(dir.join("locked.txt"))
        .unwrap();
    let (is_error, text) = note_search(&dir, json!({ "pattern": "needle" }));
    assert!(!is_error, "{text}");
    assert_eq!(
        text,
        "[not searched: 1 link (linked; pass the link itself as path); 1 unreadable (locked.txt)]"
    );
    let (is_error, text) = note_search(&dir.join("locked.txt"), json!({ "pattern": "needle" }));
    assert!(is_error, "{text}");
    assert!(
        text.contains("Cannot read") && text.contains("locked.txt"),
        "{text}"
    );
    let (_, text) = note_search(&dir.join("linked"), json!({ "pattern": "needle" }));
    assert!(text.ends_with("deep.txt\n1:needle"), "{text}");
    drop(lock);
    std::fs::remove_dir(dir.join("linked")).unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::remove_dir_all(&outside).unwrap();
}

#[test]
fn filters_that_pass_no_file_are_named() {
    let dir = temp_dir("rust-fs-mcp-note-nofile");
    write_tree(
        &dir,
        &[
            ("src/deep/a.rs", b"needle\n"),
            (".github/ci.yml", b"needle\n"),
        ],
    );
    let (_, text) = note_search(
        &dir,
        json!({ "pattern": "needle", "filePattern": "*.java|*.kt", "excludePatterns": ["*.md"] }),
    );
    assert!(
        text.starts_with(
            "[0 files searched: none passed filePattern *.java|*.kt and excludePatterns *.md; globs are relative to path and use /"
        ),
        "{text}"
    );
    let (_, text) = note_search(
        &dir,
        json!({ "pattern": "needle", "filePattern": ".github/**" }),
    );
    assert!(
        text.contains("0 matches here, but 1 in .github (includeHidden: true)"),
        "{text}"
    );
    std::fs::create_dir(dir.join("empty")).unwrap();
    let (_, text) = note_search(&dir.join("empty"), json!({ "pattern": "needle" }));
    assert_eq!(text, "[0 files searched: no visible file under path]");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn exclude_patterns_drop_files_like_path_find() {
    let dir = temp_dir("rust-fs-mcp-note-exclude");
    write_tree(
        &dir,
        &[
            ("a.rs", b"needle\n"),
            ("a.md", b"needle\n"),
            ("deep/b.rs", b"needle\n"),
            ("node_modules/c.rs", b"needle\n"),
        ],
    );
    let names = |extra: Value| {
        let mut item = extra;
        item["pattern"] = json!("needle");
        let text = note_search(&dir, item).1;
        ["a.rs", "a.md", "deep/b.rs", "node_modules"]
            .into_iter()
            .filter(|name| text.contains(name))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(json!({ "excludePatterns": ["*.md", "deep/", "node_modules"] })),
        ["a.rs"]
    );
    assert_eq!(
        names(json!({ "excludePatterns": ["!*.md", "node_modules"] })),
        ["a.rs", "deep/b.rs"]
    );
    // 포함 glob보다 우선
    assert_eq!(
        names(json!({ "filePattern": "*.rs", "excludePatterns": ["deep/**", "node_modules"] })),
        ["a.rs"]
    );
    for bad in [json!("*.md"), json!([1])] {
        let (is_error, text) =
            note_search(&dir, json!({ "pattern": "needle", "excludePatterns": bad }));
        assert!(is_error, "{text}");
        assert!(text.contains("array of glob strings"), "{text}");
    }
    let (is_error, text) = note_search(
        &dir,
        json!({ "pattern": "needle", "excludePatterns": ["[z-a]"] }),
    );
    assert!(
        is_error && text.contains("Invalid excludePatterns glob"),
        "{text}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn multiline_match_keeps_its_trailing_blank_lines() {
    let dir = temp_dir("rust-fs-mcp-note-blank");
    write_tree(
        &dir,
        &[("a.txt", b"a\n\n\n\nb\n"), ("b.txt", b"a\r\nb\r\n")],
    );
    let result = regex_item(&json!({
        "path": dir.join("a.txt").display().to_string(),
        "pattern": r"\n{3,}",
        "multiline": true,
        "contextLines": 0
    }));
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    assert!(text.ends_with("1:a\n2:\n3:\n4:"), "{text}");
    assert_eq!(result.structured.unwrap()["totalCount"], 4);
    // CRLF 파일에서 \n만 쓴 패턴
    let search = |pattern: &str| {
        let item = json!({ "pattern": pattern, "multiline": true });
        note_search(&dir.join("b.txt"), item).1
    };
    assert!(search(r"a\nb").contains(r"write /r?/n for /n"));
    assert!(search(r"a\r?\nb").ends_with("1:a\n2:b"));
    assert_eq!(search(r"zzz"), "");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn batch_items_share_the_budget_and_report_totals() {
    let dir = temp_dir("rust-fs-mcp-note-batch");
    write_tree(
        &dir,
        &[
            (
                "big.txt",
                b"needle with some filler text\n".repeat(20_000).as_slice(),
            ),
            ("small.txt", b"needle only\n"),
        ],
    );
    let item = |name: &str| {
        json!({
            "path": dir.join(name).display().to_string(),
            "pattern": "needle",
            "contextLines": 0
        })
    };
    let result = handle_search_file_contents(&json!({
        "items": [item("big.txt"), item("small.txt"), item("big.txt")]
    }));
    let text = result.content[0]["text"].as_str().unwrap_or_default();
    let shown = text.lines().filter(|line| line.contains(":needle")).count();
    let rows = result.structured.as_ref().unwrap()["results"].clone();
    let totals = [0, 1, 2].map(|index| rows[index]["data"]["totalCount"].as_u64().unwrap());
    assert_eq!(totals, [20_000, 1, 20_000]);
    // 안내의 보인 수는 실제 행 수
    let noted: usize = text
        .lines()
        .filter_map(|line| {
            let rest = line.strip_prefix('[')?;
            let (count, _) = rest.split_once(" of 20000 matching lines shown")?;
            count.parse::<usize>().ok()
        })
        .sum();
    assert_eq!(noted + 1, shown, "{}", &text[..300]);
    assert!(text.contains("1:needle only"));
    assert_eq!(rows[0]["data"]["limitReached"], true);
    assert!(rows[1]["data"]["limitReached"].is_null());
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn heavy_repetition_leaves_the_process_only_on_a_long_line() {
    let dir = temp_dir("rust-fs-mcp-note-handover");
    let long = b"ab".repeat(200_000);
    write_tree(&dir, &[("a.txt", b"abab\nac\n".repeat(60_000).as_slice())]);
    let hands_over = |pattern: &str| {
        let item = json!({ "path": dir.display().to_string(), "pattern": pattern });
        let prepared = prepare_search(&item, usize::MAX).unwrap().unwrap();
        finish_search(&prepared).unwrap().is_none()
    };
    assert!(!hands_over("[ab]*a[ab]{20}c"));
    write_tree(&dir, &[("long.txt", long.as_slice())]);
    assert!(hands_over("[ab]*a[ab]{20}c"));
    assert!(hands_over("(?:[ab]{0,4}a){3}[ab]{0,4}c"));
    assert!(!hands_over("[ab]*a[ab]{10}c"));
    // 워커가 없으면 같은 프로세스에서 완료
    let (is_error, text) = note_search(&dir, json!({ "pattern": "[ab]*a[ab]{20}c" }));
    assert!(!is_error, "{text}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn look_around_counts_join_the_skip_line() {
    assert_eq!(
        describe_skips(&[], Vec::new(), false, (2, 1)).unwrap(),
        "[not searched: 2 lines past the look-around backtrack limit; 1 file past the look-around backtrack limit]"
    );
    assert!(describe_skips(&[], Vec::new(), true, (0, 0)).is_none());

    // 실제 검색: 줄 1은 한도 초과, 줄 2는 정상
    let dir = temp_dir("rust-fs-mcp-note-gaveup");
    let hard = format!("{}b\n", "a".repeat(40));
    write_tree(&dir, &[("a.txt", format!("{hard}ab\n").as_bytes())]);
    let pattern = r"(?:(?=a)a+)+c|b$";
    let (_, text) = note_search(&dir, json!({ "pattern": pattern }));
    let note = "[not searched: 1 line past the look-around backtrack limit]";
    assert!(text.starts_with(note), "{text}");
    assert!(text.ends_with("2:ab"), "{text}");
    let (_, text) = note_search(&dir, json!({ "pattern": pattern, "multiline": true }));
    assert_eq!(
        text,
        "[not searched: 1 file past the look-around backtrack limit]"
    );
    // 다시 확인한 폴더에서 포기하면 "없음" 아님
    write_tree(
        &dir,
        &[("a.txt", b"hay\n"), ("logs/b.txt", hard.as_bytes())],
    );
    write_tree(&dir, &[(".git/HEAD", b""), (".gitignore", b"logs/\n")]);
    let (_, text) = note_search(&dir, json!({ "pattern": pattern }));
    assert_eq!(
        text,
        "[not searched: .gitignore (includeHidden: true); logs (respectGitignore: false)]"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

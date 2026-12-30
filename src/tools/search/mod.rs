//! mod.rs
//! tools::search::mod
//!
//! Content regex search tool: search-file-contents.
//! In-process engine built on ripgrep's own libraries (grep-searcher + ignore rules,
//! path-ordered parallel walk): removes the ~16ms per-search rg spawn and the PATH dependency while keeping
//! the rg-compatible contract (default excludes, filePattern globs, context lines,
//! maxResults match cap, timeout, literal fallback, "path / N:line" output shape).
//! A heading is ./ plus the path below the searched folder, in the separator style of the request;
//! a searched file has none, because the reply's item line already names it.
//! Submodules: matcher (regex engines, smart-case), walk (parallel walk, sinks, budgets),
//! find (find-paths-by-attributes, fd-style name and metadata filters), passed (what a find-paths-by-attributes walk skipped), ast (ast-grep CLI rewrite edits for replace-pattern-in-files mode "ast").
//! A fancy-regex item runs whole in a kill-able worker process (core::isolate), killed at timeout_ms + 1 s;
//! a counted-repetition item moves there when it meets a line past 256 KB.
//! outputMode answers like rg -l, -c, or -o instead of whole lines, and invertMatch like rg -v.
//! Whatever a call leaves out or reads differently is named in one line above the matches.
//! A search cut by maxResults or the output budget counts every matching line for a short extra time.
//!

mod ast;
pub(crate) mod find;
mod matcher;
mod passed;
#[cfg(test)]
mod tests;
mod walk;

pub(crate) use ast::{AstEdit, AstRewriteSpec, collect_ast_edits};
pub use find::handle_find_paths_by_attributes;

use crate::core::batch::{BatchItem, SEARCH_PLAN, create_batch_response, run_batch_parallel};
use crate::core::config::describe_nearby;
use crate::core::isolate::{WorkerError, run_in_worker};
use crate::core::response::{RawResult, max_output_bytes};
use crate::tools::args::common::{bool_field, item_content, path_in_heavy_dir, readable_path};
use grep_searcher::Encoding;
use matcher::{
    PatternOpts, SearchMatcher, Unsupported, build_fancy_matcher, build_matcher,
    classify_unsupported, has_uppercase_literal, is_fancy_syntax_error, parse_error_gist,
};
use regex_syntax::hir::HirKind;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use walk::{LINE_LIMIT_BYTES, Opens, OutputMode, SearchSpec, SkipGroup, SkipReason};
use walk::{count_matches, report_skips, run_native_search};

const SEARCH_BACKEND: &str = "native-grep";
// 기본 타임아웃은 Codex 계열 tools/call 30초 상한 안쪽이면서 대형 트리를 감당하는 25초.
const SEARCH_TIMEOUT_MS: u64 = 25_000;
// 줄 길이 상한 (rg --max-columns)
const DEFAULT_MAX_COLUMNS: usize = 500;
// 워커 kill 유예 (자체 timeout_ms 반환 여유)
const WORKER_GRACE_MS: u64 = 1_000;
// 반복 전개 수: 2MB 한 줄 실측(2026-12) 12회 41ms, 16회 531ms, 40회 2.3s
const HEAVY_REPEATS: u64 = 16;
// 묶음 항목 최소 몫
const MIN_ITEM_BYTES: usize = 1_024;
const DEFAULT_CONTEXT: usize = 2;

// 잘린 까닭 (안내할 대처)
#[derive(Clone, Copy)]
enum CutBy {
    MaxResults,
    // 매치 줄은 전부 보이고 문맥 줄만 잘림
    Context,
    // 컨텍스트 줄 수
    FileBudget(usize),
    TreeBudget(usize),
    SharedBudget,
}

#[derive(Clone, Debug)]
struct SearchSession {
    // 패턴 해석 안내
    pattern_note: Option<String>,
    skip_note: Option<String>,
    lines: Vec<String>,
    // 전체 매치 줄 수 (total_exact 가 아니면 하한)
    total: usize,
    total_exact: bool,
    // Count 의 결과 파일 수
    file_count: Option<usize>,
    single_file: bool,
    limit_note: Option<String>,
    backend: String,
    partial: bool,
    timed_out: bool,
    limit_reached: bool,
}

// 1. Search tool --------------------------------------------------------------
pub fn handle_search_file_contents(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let mut results = run_batch_parallel(items, SEARCH_PLAN, regex_item);
    share_output(items, &mut results, max_output_bytes() * 4 / 5);
    create_batch_response("search-file-contents", results, true)
}
// 묶음 예산 분배: 작은 항목은 온전히, 큰 항목은 균등 절단 뒤 안내 교체
fn share_output(items: &[Value], results: &mut [BatchItem], budget: usize) {
    let text_of = |item: &BatchItem| {
        let block = item.result.content.first();
        block
            .and_then(|block| block["text"].as_str())
            .unwrap_or_default()
            .to_string()
    };
    let sizes: Vec<usize> = results.iter().map(|item| text_of(item).len()).collect();
    if sizes.len() < 2 || sizes.iter().sum::<usize>() <= budget {
        return;
    }
    let mut order: Vec<usize> = (0..sizes.len()).collect();
    order.sort_by_key(|&index| sizes[index]);
    let mut left = budget;
    for (position, index) in order.into_iter().enumerate() {
        let share = (left / (sizes.len() - position)).max(MIN_ITEM_BYTES);
        left = left.saturating_sub(share.min(sizes[index]));
        let item = &mut results[index];
        if sizes[index] <= share || item.result.is_error {
            continue;
        }
        let Ok(output) = read_output_mode(&items[index]) else {
            continue;
        };

        // 1. 안내 자리를 뺀 마지막 줄까지
        let fields = item.result.structured.as_ref();
        let is_set = |key: &str| fields.is_some_and(|fields| fields[key] == true);
        let total_key = if output == OutputMode::Count {
            "fileCount"
        } else {
            "totalCount"
        };
        let total = fields.and_then(|fields| fields[total_key].as_u64());
        let total = total.unwrap_or_default() as usize;
        let exact = !["totalAtLeast", "timedOut", "partial"]
            .into_iter()
            .any(is_set);
        let longest = describe_cut(total, total, exact, output, CutBy::SharedBudget);
        let text = text_of(item);
        let room = share.saturating_sub(longest.len() + 1);
        let mut rows: Vec<&str> = text[..text.floor_char_boundary(room)].split('\n').collect();
        rows.pop();
        // 이전 안내 제거
        let shown_mark = format!(" {} shown", name_unit(output));
        rows.retain(|row| !(row.starts_with('[') && row.contains(&shown_mark)));

        // 2. 매치 줄만 집계 (N: 형식, 결과 없는 헤딩 제거)
        while rows
            .last()
            .is_some_and(|row| row_kind(row, output).is_none())
        {
            rows.pop();
        }
        let shown = rows
            .iter()
            .filter(|row| row_kind(row, output) == Some(':'))
            .count();
        let note = describe_cut(shown, total, exact, output, CutBy::SharedBudget);
        rows.insert(0, &note);
        item.result.content[0]["text"] = json!(rows.join("\n"));
        if let Some(structured) = &mut item.result.structured {
            structured["limitReached"] = json!(true);
            if !exact {
                structured["totalAtLeast"] = json!(true);
            }
        }
    }
}
// 행의 종류: ':' 결과, '-' 문맥, 없음 헤딩·안내
fn row_kind(row: &str, output: OutputMode) -> Option<char> {
    if matches!(output, OutputMode::FilesWithMatches | OutputMode::Count) {
        return row.starts_with("./").then_some(':');
    }
    if !row.starts_with(|digit: char| digit.is_ascii_digit()) {
        return None;
    }
    row.trim_start_matches(|digit: char| digit.is_ascii_digit())
        .chars()
        .next()
}
fn name_unit(output: OutputMode) -> &'static str {
    match output {
        OutputMode::Content => "matching lines",
        OutputMode::FilesWithMatches | OutputMode::Count => "files",
        OutputMode::OnlyMatching => "matches",
    }
}
// 잘림 안내 한 줄: 보인 수, 전체 수, 대처
fn describe_cut(shown: usize, total: usize, exact: bool, output: OutputMode, cut: CutBy) -> String {
    let unit = name_unit(output);
    let at_least = if exact { "" } else { "at least " };
    let advice = match cut {
        CutBy::MaxResults => "; raise maxResults to see more",
        CutBy::Context => ", but the output budget cut context lines, so ask for fewer of them",
        CutBy::FileBudget(0) => "; the output budget is full, so narrow the pattern",
        CutBy::FileBudget(_) => {
            "; the output budget is full, so narrow the pattern or ask for fewer context lines"
        }
        CutBy::TreeBudget(context) if context > DEFAULT_CONTEXT => {
            "; the output budget is full, so ask for fewer context lines or narrow the pattern, filePattern, or path"
        }
        CutBy::TreeBudget(_) => {
            "; the output budget is full, so narrow the pattern, filePattern, or path"
        }
        CutBy::SharedBudget => {
            "; the items share the output budget, so narrow the pattern or send this one alone"
        }
    };
    format!("[{shown} of {at_least}{total} {unit} shown{advice}]")
}

fn regex_item(item: &Value) -> RawResult {
    search_item(item, max_output_bytes() * 4 / 5, true)
}
// fancy 항목과 긴 줄을 만난 무거운 반복만 격리 워커 (나머지 무오버헤드)
fn search_item(item: &Value, byte_budget: usize, isolates: bool) -> RawResult {
    let mut prepared = match prepare_search(item, byte_budget) {
        Ok(Some(prepared)) => prepared,
        // maxResults 0
        Ok(None) => {
            return render_session(SearchSession {
                pattern_note: None,
                skip_note: None,
                lines: Vec::new(),
                total: 0,
                total_exact: false,
                file_count: None,
                single_file: false,
                limit_note: Some("[maxResults is 0, so nothing was searched]".to_string()),
                backend: SEARCH_BACKEND.to_string(),
                partial: false,
                timed_out: false,
                limit_reached: true,
            });
        }
        Err(error) => return RawResult::error(error),
    };
    prepared.spec.hands_over &= isolates;
    let started = Instant::now();
    let timeout_ms = prepared.spec.timeout_ms;
    let is_fancy = matches!(prepared.matcher, SearchMatcher::Fancy(_));

    // 1. 프로세스 내 검색 (격리 전환이면 없음)
    if !(isolates && is_fancy) {
        match finish_search(&prepared) {
            Ok(Some(search)) => return render_session(search),
            Ok(None) => {}
            Err(error) => return RawResult::error(error),
        }
    }

    // 2. 남은 시간으로 격리 검색
    let mut job = item.clone();
    let left = timeout_ms.saturating_sub(started.elapsed().as_millis() as u64);
    if !is_fancy {
        job["timeout_ms"] = json!(left);
    }
    match isolated_search(&job, byte_budget, left) {
        Err(WorkerError::Unavailable) => {}
        Ok(result) => return result,
        Err(error) => {
            return RawResult::error(describe_worker_error(&error, timeout_ms, is_fancy));
        }
    }

    // 3. 워커 없음
    prepared.spec.hands_over = false;
    match finish_search(&prepared) {
        Ok(Some(search)) => render_session(search),
        Ok(None) => RawResult::error("search-file-contents could not run in-process"),
        Err(error) => RawResult::error(error),
    }
}
fn render_session(search: SearchSession) -> RawResult {
    // The match lines ship in the text body once; structured carries metadata only instead of
    // re-sending the same lines as a JSON array.
    // 상태 표식 본문 앞 배치 (절단 대비)
    let mut notes = Vec::new();
    notes.extend(search.pattern_note.as_deref());
    if search.timed_out {
        notes.push(if search.single_file {
            "[search stopped at the time budget; results are partial. Narrow the pattern or raise timeout_ms]"
        } else {
            "[search stopped at the time budget; results are partial. Narrow the path or raise timeout_ms]"
        });
    }
    notes.extend(search.limit_note.as_deref());
    notes.extend(search.skip_note.as_deref());
    notes.extend(search.lines.iter().map(String::as_str));
    let text = notes.join("\n");
    let backend = search.backend;
    // totalCount counts all matching lines found (files or matches by outputMode), not only the shown ones
    let mut structured = json!({
        "backend": &backend,
        "totalCount": search.total
    });
    if let Some(file_count) = search.file_count {
        structured["fileCount"] = json!(file_count);
    }
    for (key, flag) in [
        ("partial", search.partial),
        ("timedOut", search.timed_out),
        ("limitReached", search.limit_reached),
        ("totalAtLeast", search.partial || !search.total_exact),
    ] {
        if flag {
            structured[key] = json!(true);
        }
    }
    let mut result = RawResult::structured(text, structured);
    result.meta.insert("backend".to_string(), json!(backend));
    result
}

// 2. In-process search runner -------------------------------------------------
struct Prepared {
    spec: SearchSpec,
    matcher: SearchMatcher,
    backend: String,
    pattern_note: Option<String>,
    // 다른 이유로 0건일 때만 쓰는 CRLF 안내
    bare_newline: bool,
    // CRLF의 두 글자 사이를 가리키는 패턴
    cr_before_end: bool,
    // 긴 줄에서 느린 반복 (워커 안 재집계도 중단)
    heavy_repeats: bool,
}
// 줄 단위 검색과 어긋나는 패턴 특성
#[derive(Default)]
struct PatternTraits {
    has_newline: bool,
    needs_newline: bool,
    repeats: u64,
}
fn study_pattern(pattern: &str, opts: &PatternOpts, is_literal: bool) -> PatternTraits {
    // 1. 고정 문자열
    if is_literal {
        let has_newline = pattern.contains('\n');
        return PatternTraits {
            has_newline,
            needs_newline: has_newline,
            repeats: 0,
        };
    }
    if !["\n", "\\n", "\\x", "\\u", "{"]
        .iter()
        .any(|mark| pattern.contains(mark))
    {
        return PatternTraits::default();
    }
    let parsed = regex_syntax::ParserBuilder::new()
        .utf8(false)
        .multi_line(true)
        .dot_matches_new_line(opts.multiline)
        .build()
        .parse(pattern);

    // 2. 선형 엔진 밖 문법 (필수 여부 판정 불가)
    let Ok(hir) = parsed else {
        let tail_of = |(at, _): (usize, &str)| pattern[..at].bytes().rev();
        return PatternTraits {
            has_newline: pattern
                .match_indices("\\n")
                .any(|found| tail_of(found).take_while(|byte| *byte == b'\\').count() % 2 == 0),
            ..PatternTraits::default()
        };
    };

    // 3. 리터럴 줄바꿈과 반복 전개 수 (needed: 매치마다 반드시 지나는 경로)
    let mut traits = PatternTraits::default();
    let mut pending = vec![(&hir, 1u64, true)];
    while let Some((node, factor, needed)) = pending.pop() {
        match node.kind() {
            HirKind::Literal(literal) if literal.0.contains(&b'\n') => {
                traits.has_newline = true;
                traits.needs_newline |= needed;
            }
            HirKind::Repetition(repeat) => {
                let count = u64::from(repeat.max.unwrap_or(repeat.min)).max(1);
                let factor = factor.saturating_mul(count);
                if count > 1 {
                    traits.repeats = traits.repeats.saturating_add(factor);
                }
                pending.push((&repeat.sub, factor, needed && repeat.min > 0));
            }
            HirKind::Capture(capture) => pending.push((&capture.sub, factor, needed)),
            HirKind::Concat(parts) => {
                pending.extend(parts.iter().map(|part| (part, factor, needed)));
            }
            HirKind::Alternation(parts) => {
                pending.extend(parts.iter().map(|part| (part, factor, false)));
            }
            _ => {}
        }
    }
    traits
}
fn prepare_search(item: &Value, byte_budget: usize) -> Result<Option<Prepared>, String> {
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return Err("path must be a string".to_string());
    };
    let root = readable_path(path)?;
    // 없는 경로 오류 처리
    if fs::metadata(&root).is_err() {
        return Err(format!(
            "Path does not exist: {}{}",
            root.display(),
            describe_nearby(&root)
        ));
    }
    let pattern = read_pattern(item)?;
    let opts = PatternOpts {
        // 미지정 시 smart-case
        ignore_case: item
            .get("ignoreCase")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| {
                !has_uppercase_literal(&pattern, bool_field(item, "literal", false))
            }),
        literal: bool_field(item, "literal", false),
        multiline: bool_field(item, "multiline", false),
        word_match: bool_field(item, "wordMatch", false),
    };
    let include_hidden = bool_field(item, "includeHidden", false);
    let max_results = item
        .get("maxResults")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(usize::MAX);
    if max_results == 0 {
        return Ok(None);
    }
    let encoding = match item.get("encoding").and_then(Value::as_str) {
        Some(label) => Some(
            Encoding::new(label).map_err(|error| format!("Invalid encoding '{label}': {error}"))?,
        ),
        None => None,
    };
    let max_columns = match item.get("maxColumns").and_then(Value::as_u64) {
        Some(0) => usize::MAX,
        Some(value) => value as usize,
        None => DEFAULT_MAX_COLUMNS,
    };
    // 출력 방식 (줄을 보이지 않는 방식은 문맥 없음)
    let output = read_output_mode(item)?;
    let invert_match = bool_field(item, "invertMatch", false);
    if invert_match && output == OutputMode::OnlyMatching {
        return Err(
            "a line without a match has no matched part; drop invertMatch or outputMode only_matching"
                .to_string(),
        );
    }
    let shows_context = output == OutputMode::Content;
    // 한쪽만 보내면 반대쪽은 0 (rg -A, -B)
    let line_count = |key: &str| {
        item.get(key)
            .and_then(Value::as_u64)
            .filter(|_| shows_context)
            .map(|count| count as usize)
    };
    let (before, after) = (line_count("beforeLines"), line_count("afterLines"));
    // 제외 검색의 문맥은 빼려던 줄이라 요청할 때만
    let bare = !shows_context || invert_match || before.or(after).is_some();
    let both = line_count("contextLines").unwrap_or(if bare { 0 } else { DEFAULT_CONTEXT });
    let spec = SearchSpec {
        include_hidden,
        respect_ignore: bool_field(item, "respectGitignore", true),
        file_globs: split_patterns(item.get("filePattern").and_then(Value::as_str)),
        exclude_globs: match item.get("excludePatterns") {
            Some(globs) => serde_json::from_value(globs.clone())
                .map_err(|_| "excludePatterns must be an array of glob strings".to_string())?,
            None => Vec::new(),
        },
        // 기본 제외: 대형 산출물 디렉터리(node_modules/target, hidden 시 .git)가 시간 예산
        // 소진의 주범. 검색 루트가 그 내부이거나 noDefaultExcludes:true면 적용하지 않는다.
        default_excludes: !bool_field(item, "noDefaultExcludes", false)
            && !path_in_heavy_dir(&root),
        before: before.unwrap_or(both),
        after: after.unwrap_or(both),
        max_results,
        max_columns,
        // 응답 예산 80% 수집 (이스케이프 여유)
        byte_budget,
        timeout_ms: item
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(SEARCH_TIMEOUT_MS),
        multiline: opts.multiline,
        invert_match,
        output,
        // 비ASCII를 찾는 패턴만 줄 인코딩 확인
        korean: encoding.is_none()
            && (!pattern.is_ascii()
                || (!opts.literal
                    && ["\\p", "\\x", "\\u"]
                        .iter()
                        .any(|mark| pattern.contains(mark)))),
        hands_over: false,
        encoding,
        root,
        count_only: false,
        slash_headings: cfg!(windows) && !path.contains('\\'),
    };
    let mut parse_error = None;
    let (matcher, backend) = if opts.literal {
        // 명시 literal은 rg -F 계약: 메타문자 이스케이프 없이 고정 문자열을 찾는다.
        let matcher = build_matcher(&pattern, &opts, true)
            .map_err(|error| format!("Invalid literal pattern: {error}"))?;
        (
            SearchMatcher::Linear(matcher),
            format!("{SEARCH_BACKEND} (literal)"),
        )
    } else {
        match build_matcher(&pattern, &opts, false) {
            Ok(matcher) => (SearchMatcher::Linear(matcher), SEARCH_BACKEND.to_string()),
            Err(error) => match classify_unsupported(&error) {
                // 크기 초과는 fancy로도 해결 불가: 반복 축소/분할 힌트로 거절한다.
                Some(Unsupported::TooBig(limit)) => {
                    return Err(format!(
                        "pattern compiles past the {limit}-byte engine limit; shrink bounded repetitions or split the search"
                    ));
                }
                // lookaround/backreference는 backtracking 엔진(fancy-regex)으로 실제 매칭한다.
                Some(Unsupported::Fancy) => match build_fancy_matcher(&pattern, &opts) {
                    Ok(matcher) => (
                        SearchMatcher::Fancy(matcher),
                        format!("{SEARCH_BACKEND} (fancy: lookaround/backreference)"),
                    ),
                    // fancy 문법 오류도 리터럴 1회 폴백
                    Err(inner) if is_fancy_syntax_error(&inner) => {
                        let matcher = build_matcher(&pattern, &opts, true)
                            .map_err(|escaped| format!("Invalid search pattern: {escaped}"))?;
                        parse_error = Some(inner.to_string());
                        (
                            SearchMatcher::Linear(matcher),
                            format!("{SEARCH_BACKEND} (literal fallback: {inner})"),
                        )
                    }
                    Err(inner) => {
                        return Err(format!(
                            "Invalid search pattern (backtracking engine): {inner}"
                        ));
                    }
                },
                // 순수 문법 오류만 리터럴 검색으로 1회 폴백하고 라벨에 파스 오류 요지를 남긴다.
                None => {
                    let matcher = build_matcher(&pattern, &opts, true)
                        .map_err(|inner| format!("Invalid search pattern: {inner}"))?;
                    let gist = parse_error_gist(&error).to_string();
                    let label = format!("{SEARCH_BACKEND} (literal fallback: {gist})");
                    parse_error = Some(gist);
                    (SearchMatcher::Linear(matcher), label)
                }
            },
        }
    };

    // 앞뒤 줄을 보는 look-around 는 일치한 줄만으로 다시 찾을 수 없음
    let is_fancy = matches!(matcher, SearchMatcher::Fancy(_));
    if output == OutputMode::OnlyMatching && opts.multiline && is_fancy {
        return Err(
            "outputMode only_matching does not work with look-around or backreferences under multiline: true; drop one of them"
                .to_string(),
        );
    }

    // 패턴 해석이 결과를 비우는 경우
    let is_literal = opts.literal || parse_error.is_some();
    let traits = study_pattern(&pattern, &opts, is_literal);
    if !opts.multiline && traits.needs_newline {
        return Err(
            "the pattern contains a newline, and a line-by-line search never matches one; set multiline: true"
                .to_string(),
        );
    }
    let newline_note = (!opts.multiline && traits.has_newline).then(|| {
        "[\\n in the pattern never matches line by line; set multiline: true to use it]".to_string()
    });
    let pattern_note = match parse_error {
        Some(error) => Some(format!(
            "[invalid regex ({error}); searched as literal text]"
        )),
        None => newline_note,
    };
    Ok(Some(Prepared {
        spec: SearchSpec {
            hands_over: traits.repeats >= HEAVY_REPEATS,
            ..spec
        },
        matcher,
        backend,
        pattern_note,
        bare_newline: traits.has_newline && !pattern.contains("\\r") && !pattern.contains('\r'),
        cr_before_end: !is_literal && pattern.contains("\\r$"),
        heavy_repeats: traits.repeats >= HEAVY_REPEATS,
    }))
}
// 격리 전환이면 없음
fn finish_search(prepared: &Prepared) -> Result<Option<SearchSession>, String> {
    let Prepared { spec, matcher, .. } = prepared;
    let mut outcome = run_native_search(spec, matcher)?;
    if outcome.handed_over {
        return Ok(None);
    }

    // 1. 수집분 있는 타임아웃은 부분 성공
    let single_file = fs::metadata(&spec.root).is_ok_and(|meta| meta.is_file());
    if outcome.timed_out && outcome.lines.is_empty() {
        let narrow = if single_file {
            "narrow the pattern"
        } else {
            "narrow the search path, add filePattern,"
        };
        return Err(format!(
            "{SEARCH_BACKEND} timed out after {}ms with no matches yet; {narrow} or raise timeout_ms",
            spec.timeout_ms
        ));
    }

    // 2. 읽지 못한 루트는 0건이 아닌 오류
    if outcome.partial && outcome.searched_files == 0 {
        let is_dir = fs::metadata(&spec.root).is_ok_and(|meta| meta.is_dir());
        let refused = if is_dir {
            fs::read_dir(&spec.root).err()
        } else {
            File::open(&spec.root).err()
        };
        if let Some(error) = refused {
            return Err(format!("Cannot read {}: {error}", spec.root.display()));
        }
    }

    // 3. 건너뛴 항목 안내
    let count_given_up = || match matcher {
        SearchMatcher::Fancy(adapter) => (
            adapter.given_up.lines.load(Ordering::Relaxed),
            adapter.given_up.files.load(Ordering::Relaxed),
        ),
        SearchMatcher::Linear(_) => (0, 0),
    };
    let gave_up = count_given_up();
    let found_none = outcome.match_lines == 0;
    let mut hints = Vec::new();
    if found_none && outcome.searched_files == 0 && !outcome.partial {
        hints.push(match (&spec.file_globs[..], &spec.exclude_globs[..]) {
            ([], []) => "0 files searched: no visible file under path".to_string(),
            (globs, excluded) => format!(
                "0 files searched: none passed {}; globs are relative to path and use /",
                [("filePattern", globs), ("excludePatterns", excluded)]
                    .into_iter()
                    .filter(|(_, globs)| !globs.is_empty())
                    .map(|(key, globs)| format!("{key} {}", globs.join("|")))
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
        });
    }
    if found_none && outcome.saw_crlf && prepared.bare_newline {
        hints.push("files here end lines with CRLF: write \\r?\\n for \\n".to_string());
    }
    if found_none && outcome.saw_crlf && prepared.cr_before_end {
        hints.push(
            "with multiline, $ never matches between \\r and \\n: write \\r\\n for \\r$"
                .to_string(),
        );
    }
    let lines = std::mem::take(&mut outcome.lines);
    let (match_lines, partial) = (outcome.match_lines, outcome.partial);
    let (timed_out, limit_reached) = (outcome.timed_out, outcome.limit_reached);
    let (counted, deadline) = (outcome.counted, outcome.deadline);
    let (bytes_full, hit_files) = (outcome.bytes_full, outcome.hit_files);
    let mut skips = report_skips(spec, matcher, outcome, found_none)?;
    // 포기한 줄이 있으면 전부 확인한 것이 아님
    if count_given_up() != gave_up {
        skips.iter_mut().for_each(|group| group.complete = false);
    }

    // 4. 상한 뒤까지의 전체 매치 수
    // Count 는 끝까지 검색했으므로 재집계 없음
    let sums_files = spec.output == OutputMode::Count;
    let mut total = if sums_files { counted } else { match_lines };
    let mut total_exact = !(timed_out || partial);
    let needs_recount = limit_reached && !sums_files;
    if needs_recount {
        total = counted.max(match_lines);
        total_exact = false;
    }
    // fancy는 한 번의 매치를 중단할 수 없어 하한만 알림
    if needs_recount && !timed_out && matches!(matcher, SearchMatcher::Linear(_)) {
        let (recounted, complete) = count_matches(spec, matcher, deadline, prepared.heavy_repeats)?;
        total = total.max(recounted);
        total_exact = complete;
    }
    // 매치 줄을 전부 보였으면 문맥 줄이 잘렸을 때만 잘림
    let available = if sums_files { hit_files } else { total };
    let shows_all = (total_exact || sums_files) && available == match_lines;
    let cuts_context = bytes_full && spec.output == OutputMode::Content;
    let limit_reached = limit_reached && (cuts_context || !shows_all);
    let limit_note = limit_reached.then(|| {
        let cut = if shows_all {
            CutBy::Context
        } else if match_lines >= spec.max_results {
            CutBy::MaxResults
        } else if single_file {
            CutBy::FileBudget(spec.before.max(spec.after))
        } else {
            CutBy::TreeBudget(spec.before.max(spec.after))
        };
        describe_cut(match_lines, available, total_exact, spec.output, cut)
    });

    // 읽지 못한 파일(잠김 등)이 있어도 수집된 매치는 부분 결과로 살린다.
    let backend = &prepared.backend;
    let backend = if partial {
        format!("{backend} (partial: some files were unreadable)")
    } else {
        backend.clone()
    };
    Ok(Some(SearchSession {
        pattern_note: prepared.pattern_note.clone(),
        skip_note: describe_skips(&skips, hints, found_none, gave_up),
        lines,
        total,
        total_exact,
        file_count: sums_files.then_some(hit_files),
        single_file,
        limit_note,
        backend,
        partial: partial || gave_up != (0, 0),
        timed_out,
        limit_reached,
    }))
}
// 건너뛴 항목 한 줄 (없으면 없음)
fn describe_skips(
    skips: &[SkipGroup],
    hints: Vec<String>,
    found_none: bool,
    gave_up: (usize, usize),
) -> Option<String> {
    let list_names = |names: &[String], count: usize| {
        let shown = names.len().min(2);
        let more = match count - shown {
            0 => String::new(),
            rest => format!(" +{rest} more"),
        };
        format!("{}{more}", names[..shown].join(", "))
    };
    let list_options = |opens: Opens| {
        [
            (opens.default_excludes, "noDefaultExcludes: true"),
            (opens.gitignore, "respectGitignore: false"),
            (opens.hidden, "includeHidden: true"),
        ]
        .into_iter()
        .filter_map(|(needed, option)| needed.then_some(option))
        .collect::<Vec<_>>()
        .join(", ")
    };
    let mut parts = hints;

    // 1. 걸러낸 항목에서 찾은 매치
    let found: Vec<String> = skips
        .iter()
        .filter_map(|group| match group.reason {
            SkipReason::Filtered(opens) if group.found > 0 => Some(format!(
                "{}{} in {} ({})",
                if group.complete { "" } else { "at least " },
                group.found,
                list_names(&group.found_in, group.found_in.len()),
                list_options(opens)
            )),
            _ => None,
        })
        .collect();
    if !found.is_empty() {
        parts.push(format!("0 matches here, but {}", found.join("; ")));
    }

    // 2. 검색하지 않은 항목
    let mut checked = Vec::new();
    let mut missed = Vec::new();
    for group in skips {
        let names = list_names(&group.names, group.count);
        let count = group.count;
        let plural = if count == 1 { "" } else { "s" };
        let limit_mb = LINE_LIMIT_BYTES / 1024 / 1024;
        missed.push(match group.reason {
            // 0건이면 찾은 곳은 위에서 알림
            SkipReason::Filtered(_) if group.found > 0 => continue,
            SkipReason::Filtered(_) if group.complete => {
                checked.push(names);
                continue;
            }
            // 결과가 있으면 .gitignore·hidden 제외는 문서화된 기본값
            SkipReason::Filtered(opens) if !found_none && (opens.gitignore || opens.hidden) => {
                continue;
            }
            SkipReason::Filtered(opens) => format!("{names} ({})", list_options(opens)),
            SkipReason::Link => {
                format!("{count} link{plural} ({names}; pass the link itself as path)")
            }
            SkipReason::Binary => format!("{count} binary file{plural} ({names})"),
            SkipReason::CutAtNul => format!("text after a NUL byte ({names})"),
            SkipReason::TooLarge => {
                format!("{count} file{plural} past {limit_mb} MB without a line end or in multiline ({names})")
            }
            SkipReason::Unreadable => format!("{count} unreadable ({names})"),
        });
    }
    if found.is_empty() && !checked.is_empty() {
        parts.push(format!(
            "0 matches, also none in the skipped {}",
            checked.join(", ")
        ));
    }
    let (lines, files) = gave_up;
    for (count, unit) in [(lines, "line"), (files, "file")] {
        if count > 0 {
            let plural = if count == 1 { "" } else { "s" };
            missed.push(format!(
                "{count} {unit}{plural} past the look-around backtrack limit"
            ));
        }
    }
    if !missed.is_empty() {
        parts.push(format!("not searched: {}", missed.join("; ")));
    }
    (!parts.is_empty()).then(|| format!("[{}]", parts.join(". ")))
}

// 3. Isolated fancy-regex search ----------------------------------------------
// 부모: 항목 전체를 워커에 위임, 기한 초과 시 kill
fn isolated_search(
    item: &Value,
    byte_budget: usize,
    timeout_ms: u64,
) -> Result<RawResult, WorkerError> {
    let job = json!({ "op": "search-file-contents", "item": item, "byteBudget": byte_budget });
    let kill_after = Duration::from_millis(timeout_ms.saturating_add(WORKER_GRACE_MS));
    let mut reply = run_in_worker(&job, kill_after)?;
    let Some(Value::Array(content)) = reply.get_mut("content").map(Value::take) else {
        return Err(WorkerError::Protocol(
            "search-file-contents reply has no content array".to_string(),
        ));
    };
    let Some(is_error) = reply["isError"].as_bool() else {
        return Err(WorkerError::Protocol(
            "search-file-contents reply has no isError flag".to_string(),
        ));
    };
    let mut structured = reply.get_mut("structured").map(Value::take);
    if let Some(Value::Object(fields)) = &mut structured {
        fields.insert("isolated".to_string(), json!(true));
    }
    let meta = match reply.get_mut("meta").map(Value::take) {
        Some(Value::Object(meta)) => meta,
        _ => serde_json::Map::new(),
    };
    Ok(RawResult {
        content,
        structured: structured.filter(|value| !value.is_null()),
        is_error,
        meta,
    })
}
fn describe_worker_error(error: &WorkerError, timeout_ms: u64, is_fancy: bool) -> String {
    match error {
        WorkerError::TimedOut(killed_after) if !is_fancy => format!(
            "search-file-contents stopped: the counted repetition in the pattern was too slow on a very long line to stop at timeout_ms {timeout_ms} ms, so its isolated worker was killed after {} ms and no partial results exist; lower the repetition count or skip the file with excludePatterns",
            killed_after.as_millis()
        ),
        other if !is_fancy => format!("search-file-contents failed: {other}"),
        WorkerError::TimedOut(killed_after) => format!(
            "fancy-regex search stopped: the backtracking engine could not stop at timeout_ms {timeout_ms} ms, so its isolated worker was killed after {} ms and no partial results exist; simplify the look-around or narrow the path",
            killed_after.as_millis()
        ),
        other => format!("fancy-regex search failed: {other}"),
    }
}
// 워커: 같은 항목 로직을 프로세스 내 실행
pub fn run_isolated_search(job: &Value) -> Result<Value, String> {
    let Some(byte_budget) = job["byteBudget"]
        .as_u64()
        .and_then(|budget| usize::try_from(budget).ok())
    else {
        return Err("search-file-contents job needs a byteBudget".to_string());
    };
    let result = search_item(&job["item"], byte_budget, false);
    Ok(json!({
        "content": result.content,
        "structured": result.structured,
        "isError": result.is_error,
        "meta": result.meta
    }))
}

// 4. Argument readers ---------------------------------------------------------
fn split_patterns(pattern: Option<&str>) -> Vec<String> {
    pattern
        .into_iter()
        .flat_map(|value| value.split('|'))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}
fn read_output_mode(item: &Value) -> Result<OutputMode, String> {
    let Some(name) = item.get("outputMode").and_then(Value::as_str) else {
        return Ok(OutputMode::Content);
    };
    match name {
        "content" => Ok(OutputMode::Content),
        "files_with_matches" => Ok(OutputMode::FilesWithMatches),
        "count" => Ok(OutputMode::Count),
        "only_matching" => Ok(OutputMode::OnlyMatching),
        // 스키마에 없는 값
        _ => Err(format!(
            "Unknown outputMode '{name}' (use content|files_with_matches|count|only_matching)"
        )),
    }
}

fn read_pattern(item: &Value) -> Result<String, String> {
    // 다른 도구 인자를 들고 온 혼동 호출은 교정 힌트로 안내.
    if item.get("pattern_path").and_then(Value::as_str).is_none()
        && (item.get("start_line").is_some() || item.get("line_count").is_some())
    {
        return Err(
            "pattern is required; search-file-contents matches regex content — for start_line/line_count reads use read-file-lines"
                .to_string(),
        );
    }
    item_content(item, "pattern", "pattern_path")
}
#[cfg(test)]
mod worker_tests {
    use super::*;

    fn fixture_dir(prefix: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "foobar foobaz\nfoobar\n").unwrap();
        dir
    }

    #[test]
    fn huge_timeout_ms_does_not_overflow_the_deadline() {
        let dir = fixture_dir("rust-fs-mcp-search-huge-timeout");
        for pattern in ["foo", "foo(?=bar)"] {
            let result = handle_search_file_contents(&json!({ "items": [{
                "path": dir.display().to_string(),
                "pattern": pattern,
                "timeout_ms": u64::MAX
            }] }));
            assert!(!result.is_error, "{pattern}: {result:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn worker_job_runs_the_same_item_in_process() {
        let dir = fixture_dir("rust-fs-mcp-search-worker-job");
        let item = json!({ "path": dir.display().to_string(), "pattern": "foo(?=bar)" });
        let local = regex_item(&item);
        assert!(!local.is_error, "{local:?}");
        assert!(local.structured.as_ref().unwrap().get("isolated").is_none());
        let reply = run_isolated_search(&json!({
            "item": item,
            "byteBudget": max_output_bytes() * 4 / 5
        }))
        .unwrap();
        assert_eq!(reply["content"], json!(local.content));
        assert_eq!(reply["structured"], local.structured.clone().unwrap());
        assert_eq!(reply["isError"], false);
        let missing = run_isolated_search(&json!({ "item": {} }));
        assert!(missing.unwrap_err().contains("byteBudget"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn killed_worker_error_names_the_fancy_search() {
        let killed = describe_worker_error(
            &WorkerError::TimedOut(Duration::from_millis(2500)),
            1500,
            true,
        );
        assert!(
            killed.starts_with("fancy-regex search stopped")
                && killed.contains("timeout_ms 1500 ms")
                && killed.contains("killed after 2500 ms"),
            "{killed}"
        );
        let crashed = describe_worker_error(
            &WorkerError::Crashed {
                code: Some(101),
                stderr: "panicked at fancy".to_string(),
            },
            1500,
            true,
        );
        assert!(
            crashed.contains("exit code 101: panicked at fancy"),
            "{crashed}"
        );
    }
    #[test]
    fn fancy_syntax_errors_fall_back_to_literal_at_user_positions() {
        let dir = fixture_dir("rust-fs-mcp-search-fancy-fallback");
        std::fs::write(
            dir.join("b.txt"),
            "lit (?<=x)a)|(b end\nonly a here\nonly b here\nlit (a)\\1)|(b end\n",
        )
        .unwrap();
        let path = dir.display().to_string();
        for (pattern, line, position) in [(r"(?<=x)a)|(b", 1, 7), (r"(a)\1)|(b", 4, 5)] {
            for word_match in [false, true] {
                let response = crate::tools::dispatch_tool_call(
                    "search-file-contents",
                    Some(json!({ "items": [{
                        "path": path,
                        "pattern": pattern,
                        "wordMatch": word_match,
                        "filePattern": "b.txt",
                        "contextLines": 0
                    }] })),
                );
                let status = response["_meta"]["fsMcpResult"]["status"].as_str();
                assert_eq!(status, Some("success"), "{pattern}: {response}");
                let text = response["structuredContent"]["data"]["content"][0]["text"]
                    .as_str()
                    .unwrap_or_default();
                assert!(
                    text.contains(&format!("{line}:lit {pattern} end")),
                    "{text}"
                );
                assert!(!text.contains("only"), "{text}");
                let backend = response["structuredContent"]["data"]["structuredContent"]["results"]
                    [0]["data"]["backend"]
                    .as_str()
                    .unwrap_or_default();
                assert!(backend.contains("literal fallback"), "{backend}");
                assert!(
                    backend.contains(&format!("Parsing error at position {position}:")),
                    "{pattern}: {backend}"
                );
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn unsupported_fancy_constructs_stay_errors() {
        let dir = fixture_dir("rust-fs-mcp-search-fancy-unsupported");
        let item = json!({ "path": dir.display().to_string(), "pattern": r"(?<=a+)b" });
        let result = regex_item(&item);
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(result.is_error, "{result:?}");
        assert!(text.contains("backtracking engine"), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

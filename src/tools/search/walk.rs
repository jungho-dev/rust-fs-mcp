//! walk.rs
//! tools::search::walk
//!
//! Path-ordered parallel walk, per-file grep sink, line clipping, and the match / byte / time budgets.
//! A capped search keeps the exact first matches in path order, whatever the thread timing;
//! a second count-only walk, stopped after 50 ms, then totals the matching lines.
//! Everything the walk leaves out is recorded, so a zero can say what it did not cover.
//!

use super::matcher::SearchMatcher;
use crate::core::batch::available_parallelism;
use crate::core::cancel::current_cancel_flag;
use crate::core::encoding::{LineDecoder, NulText, SNIFF_BYTES, has_utf16_bom, sniff_nul_at};
use grep_matcher::Matcher;
use grep_searcher::{
    BinaryDetection, Encoding, Searcher, SearcherBuilder, Sink, SinkContext, SinkContextKind,
    SinkFinish, SinkMatch,
};
use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use ignore::overrides::{Override, OverrideBuilder};
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BinaryHeap};
use std::ffi::OsStr;
use std::fs::{DirEntry, File};
use std::io::{self, Read};
use std::iter::once;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};
use std::{cmp, mem, thread};

// 1. Search spec and outcome --------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum OutputMode {
    Content,
    // rg -l
    FilesWithMatches,
    // rg -c
    Count,
    // rg -o
    OnlyMatching,
}
#[derive(Clone)]
pub(super) struct SearchSpec {
    pub(super) root: PathBuf,
    pub(super) include_hidden: bool,
    pub(super) respect_ignore: bool,
    pub(super) file_globs: Vec<String>,
    pub(super) exclude_globs: Vec<String>,
    pub(super) default_excludes: bool,
    // 매치 앞뒤 문맥 줄 수
    pub(super) before: usize,
    pub(super) after: usize,
    pub(super) max_results: usize,
    pub(super) max_columns: usize,
    pub(super) byte_budget: usize,
    pub(super) timeout_ms: u64,
    pub(super) multiline: bool,
    // 패턴이 없는 줄 (rg -v)
    pub(super) invert_match: bool,
    pub(super) output: OutputMode,
    pub(super) encoding: Option<Encoding>,
    // EUC-KR 줄도 표시되는 글자로 검색
    pub(super) korean: bool,
    // 매우 긴 줄에서 격리 워커로 전환
    pub(super) hands_over: bool,
    // 행을 쌓지 않고 매치 줄만 집계
    pub(super) count_only: bool,
    // 헤딩 구분자를 / 로 (요청 경로에 \ 가 없는 Windows)
    pub(super) slash_headings: bool,
}
pub(super) struct NativeOutcome {
    pub(super) lines: Vec<String>,
    // 보인 결과 수 (줄, 파일, 일치 부분)
    pub(super) match_lines: usize,
    // 상한 전의 결과 파일 수
    pub(super) hit_files: usize,
    pub(super) timed_out: bool,
    pub(super) partial: bool,
    pub(super) limit_reached: bool,
    // 출력 예산에 닿아 문맥 줄도 잘렸을 수 있음
    pub(super) bytes_full: bool,
    pub(super) handed_over: bool,
    pub(super) searched_files: usize,
    pub(super) saw_crlf: bool,
    pub(super) skips: Vec<Skip>,
    // 검색한 파일의 결과 합 (파일마다 max_results 까지, Count 는 매치 줄 전체)
    pub(super) counted: usize,
    pub(super) deadline: Option<Instant>,
}
// 건너뛴 항목을 여는 데 필요한 옵션
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Opens {
    pub(super) default_excludes: bool,
    pub(super) gitignore: bool,
    pub(super) hidden: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SkipReason {
    Filtered(Opens),
    Link,
    Binary,
    CutAtNul,
    TooLarge,
    Unreadable,
}
pub(super) struct Skip {
    place: Place,
    reason: SkipReason,
    path: PathBuf,
    is_dir: bool,
}
// 규모 추정에서 하강하지 않을 디렉터리 규칙 (walk 필터와 같은 hidden·기본 제외 기준)
#[derive(Clone, Copy)]
pub(super) struct ProbeSkip {
    pub(super) include_hidden: bool,
    pub(super) default_excludes: bool,
}
// 스레드 수 정책: 내용 스캔은 파일당 비용이 커서 중간 트리부터 워커 기동비가 회수된다
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WalkWorkload {
    ContentScan,
    NameScan,
}

// 2. Thread policy and walk size probe ----------------------------------------
// 프로브 상한: 이 개수나 PROBE_LIMIT 안에 트리가 끝나면 단일 스레드로 충분하다.
// 실측(2026-10, Windows) 단일 스레드 스캔은 40MB/2000파일에서 58ms, 8스레드 18ms이고
// 200파일/1.6MB 이하에서는 스레드 기동 비용 때문에 단일 스레드가 더 빠르다.
const WALK_PROBE_ENTRIES: usize = 256;
const WALK_PROBE_LIMIT_MS: u64 = 2;
// 내용 스캔 중간 구간: 실측(2026-11, Windows) 90파일 12.6→8.8ms, 200파일 25.6→14.0ms(1→4스레드),
// 10~32파일은 단일 스레드가 최선. 이름 스캔(find-paths-by-attributes)은 4스레드 이득이 없다(6.40 대 6.59ms).
const WALK_MID_ENTRIES: usize = 48;
const WALK_MID_THREADS: usize = 4;
// search-file-contents 단독 구간: 흔한 패턴의 상한 검색은 이 안에 끝나 프로브·스레드 기동이 없다.
const SOLO_LIMIT_US: u64 = 1_000;
const SOLO_FILE_BYTES: u64 = 1024 * 1024;
// 줄 하나(multiline은 파일)의 메모리 상한과 격리 전환 길이
pub(super) const LINE_LIMIT_BYTES: usize = 256 * 1024 * 1024;
const HAND_OVER_BYTES: usize = 256 * 1024;
// 결과 0건일 때 건너뛴 항목 확인 예산
const LOOK_LIMIT_MS: u64 = 50;
const LOOK_MATCHES: usize = 50;
// 상한 뒤 재집계 시간 (테스트는 부하에 흔들리지 않게 넉넉히)
const COUNT_LIMIT_MS: u64 = if cfg!(test) { 10_000 } else { 50 };
// find-paths-by-attributes 순회 규칙 (search-file-contents 목록 판정의 기준)
pub(super) fn ignore_walk_builder(
    root: &Path,
    include_hidden: bool,
    respect_ignore: bool,
) -> ignore::WalkBuilder {
    // hidden 스킵, 저장소 .gitignore 만 존중, 심링크 미추적.
    // global excludes·info/exclude·.ignore 제외 (호출당 고정 탐색 비용 약 7ms 실측)
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(!include_hidden)
        .ignore(false)
        .git_ignore(respect_ignore)
        .git_global(false)
        .git_exclude(false)
        .parents(respect_ignore)
        .follow_links(false);
    builder
}
// 워커 기동은 호출당 약 0.5ms/스레드(실측)이고 대형 트리에서만 회수된다. 그래서 루트가
// 파일이면 상한을 프로브하지 않고 바로 단일 스레드로, 디렉터리면 상한까지 걸어 보고 정한다.
// skip: 하위 미집계 디렉터리 규칙, workload: 중간 구간 적용 여부
pub(super) fn search_threads(root: &Path, skip: ProbeSkip, workload: WalkWorkload) -> usize {
    let file_root = std::fs::metadata(root)
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    if file_root {
        return 1;
    }
    let entries = walk_entry_probe(root, skip);
    if entries >= WALK_PROBE_ENTRIES {
        return available_parallelism().clamp(2, 12);
    }
    if workload == WalkWorkload::ContentScan && entries >= WALK_MID_ENTRIES {
        return available_parallelism().min(WALK_MID_THREADS);
    }
    1
}
// 디렉터리 엔트리만 세는 규모 추정. gitignore·overrides 필터를 태우지 않아 스캔보다
// 1~2 자릿수 싸고, 상한을 넘으면 즉시 "큰 트리"로 판정한다.
fn walk_entry_probe(root: &Path, skip: ProbeSkip) -> usize {
    let started = Instant::now();
    let mut count = 0usize;
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            count += 1;
            // 상한 도달은 물론, 시간 상한 초과도 "큰 트리"로 본다. 프로브가 느렸다는 사실 자체가
            // 단일 스레드로는 더 느려진다는 뜻이므로 여기서 작다고 판정하면 안 된다.
            if count >= WALK_PROBE_ENTRIES
                || started.elapsed() >= Duration::from_millis(WALK_PROBE_LIMIT_MS)
            {
                return WALK_PROBE_ENTRIES;
            }
            if !entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = entry.file_name();
            let hidden = name.as_encoded_bytes().first() == Some(&b'.');
            let skipped = (hidden && !skip.include_hidden)
                || (skip.default_excludes
                    && (name == "node_modules" || name == "target" || name == ".git"));
            if !skipped {
                pending.push(entry.path());
            }
        }
    }
    count
}

// 3. Ignore rules and directory listing ---------------------------------------
// - ignore 크레이트 순회와 같은 판정 순서 (overrides, .gitignore, hidden)
struct RepoRules {
    matcher: Gitignore,
    // 루트 상위 규칙 (정규 경로 기준)
    canonical: bool,
    parent: Option<Arc<RepoRules>>,
}
struct DirNode {
    // 루트부터의 형제 순번 (사전순이 경로순)
    key: Vec<u32>,
    // 저장소 밖이면 없음
    rules: Option<Arc<RepoRules>>,
    canonical_dir: Option<PathBuf>,
    // 하위까지 풀린 제외 규칙
    opens: Opens,
}
// 트리 안 경로순 위치
#[derive(Clone)]
struct Place {
    dir: Arc<DirNode>,
    rank: u32,
}
impl Ord for Place {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        let left = self.dir.key.iter().chain(once(&self.rank));
        left.cmp(other.dir.key.iter().chain(once(&other.rank)))
    }
}
impl PartialOrd for Place {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for Place {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for Place {}
// 디렉터리 하나의 규칙 추가 (저장소 표식에서 상위 규칙 차단)
fn extend_rules(
    parent: Option<&Arc<RepoRules>>,
    dir: &Path,
    starts_repo: bool,
    canonical: bool,
    failed: &Cell<bool>,
) -> Option<Arc<RepoRules>> {
    let parent = parent.filter(|_| !starts_repo).cloned();
    if parent.is_none() && !starts_repo {
        return None;
    }
    let mut builder = GitignoreBuilder::new(dir);
    let failure = builder.add(dir.join(".gitignore"));
    if canonical && failure.is_some_and(|error| !error.is_io()) {
        failed.set(true);
    }
    let matcher = builder.build().unwrap_or_else(|_| Gitignore::empty());
    if matcher.is_empty() && !starts_repo {
        return parent;
    }
    Some(Arc::new(RepoRules {
        matcher,
        canonical,
        parent,
    }))
}
// 검색 루트 노드 (상위 디렉터리 규칙 포함)
fn root_node(spec: &SearchSpec, failed: &Cell<bool>) -> DirNode {
    let canonical_dir = spec
        .respect_ignore
        .then(|| std::fs::canonicalize(&spec.root).ok())
        .flatten();
    let mut rules = None;
    if let Some(root) = &canonical_dir {
        let mut above: Vec<&Path> = root.ancestors().skip(1).collect();
        above.reverse();
        for dir in above {
            let starts_repo = dir.join(".git").exists() || dir.join(".jj").exists();
            rules = extend_rules(rules.as_ref(), dir, starts_repo, true, failed);
        }
    }
    DirNode {
        key: Vec::new(),
        canonical_dir: canonical_dir.filter(|_| rules.is_some()),
        rules,
        opens: Opens::default(),
    }
}
// 디렉터리 읽기: 제외 규칙 적용 후 경로순 작업 목록
fn list_directory(
    dir: &Path,
    mut node: DirNode,
    spec: &SearchSpec,
    overrides: &Override,
) -> TaskYield {
    let mut listed = TaskYield::default();
    let Ok(listing) = std::fs::read_dir(dir) else {
        listed.failed.set(true);
        listed.skips.push(Skip {
            place: Place {
                dir: Arc::new(node),
                rank: 0,
            },
            reason: SkipReason::Unreadable,
            path: dir.to_path_buf(),
            is_dir: true,
        });
        return listed;
    };
    let failed = &listed.failed;
    let opens = node.opens;
    let include_hidden = spec.include_hidden || opens.hidden;
    let default_excludes = spec.default_excludes && !opens.default_excludes;

    // 1. 목록·규칙 파일 확인
    let mut entries = Vec::new();
    let mut has_gitignore = false;
    let mut has_repo_marker = false;
    for entry in listing {
        let Ok(entry) = entry else {
            failed.set(true);
            continue;
        };
        let name = entry.file_name();
        has_gitignore |= name == ".gitignore";
        has_repo_marker |= name == ".git" || name == ".jj";
        entries.push((name, entry));
    }
    if spec.respect_ignore && !opens.gitignore && (has_gitignore || has_repo_marker) {
        let starts_repo =
            has_repo_marker && (dir.join(".git").exists() || dir.join(".jj").exists());
        node.rules = extend_rules(node.rules.as_ref(), dir, starts_repo, false, failed);
    }

    // 2. 제외 판정
    let mut skipped = Vec::new();
    entries.retain(|(name, entry)| {
        let Ok(kind) = entry.file_type() else {
            failed.set(true);
            return false;
        };
        let path = entry.path();
        let is_link = kind.is_symlink();
        // 끊긴 링크는 검색 대상 없음
        let is_dir =
            kind.is_dir() || (is_link && std::fs::metadata(&path).is_ok_and(|to| to.is_dir()));
        if !is_dir && !kind.is_file() && !(is_link && path.exists()) {
            return false;
        }

        // 2-1. 사용자 glob
        let mut chosen = false;
        if !overrides.is_empty() {
            let verdict = overrides.matched(&path, is_dir);
            if verdict.is_ignore() {
                return false;
            }
            chosen = verdict.is_whitelist();
        }

        // 2-2. 기본 제외·.gitignore·hidden
        let mut blocked = Opens {
            default_excludes: default_excludes
                && is_dir
                && (name == "node_modules"
                    || name == "target"
                    || (include_hidden && name == ".git")),
            ..Opens::default()
        };
        let mut rules = node.rules.as_ref().filter(|_| !chosen);
        while let Some(rule) = rules {
            let verdict = match &node.canonical_dir {
                _ if rule.matcher.is_empty() => Match::None,
                Some(base) if rule.canonical => rule.matcher.matched(base.join(name), is_dir),
                _ => rule.matcher.matched(&path, is_dir),
            };
            if !verdict.is_none() {
                blocked.gitignore = verdict.is_ignore();
                chosen = !blocked.gitignore;
                break;
            }
            rules = rule.parent.as_ref();
        }
        blocked.hidden = !chosen && !include_hidden && is_hidden(name, entry);

        // 2-3. 건너뛴 항목 기록 (저장소 내부 폴더는 hidden 검색 때만)
        if blocked == Opens::default() && !is_link {
            return true;
        }
        let reason = match blocked {
            _ if is_link && !blocked.gitignore && !blocked.hidden => SkipReason::Link,
            _ => SkipReason::Filtered(blocked),
        };
        let repo_store = name == ".git" || name == ".jj";
        let quiet_link = is_link && reason != SkipReason::Link;
        if !quiet_link && (include_hidden || !repo_store) {
            skipped.push((reason, path, is_dir));
        }
        false
    });

    // 3. 경로순 순번
    entries.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    let node = Arc::new(node);
    listed.skips = skipped
        .into_iter()
        .map(|(reason, path, is_dir)| Skip {
            place: Place {
                dir: Arc::clone(&node),
                rank: 0,
            },
            reason,
            path,
            is_dir,
        })
        .collect();
    listed.children = (0..)
        .zip(entries)
        .map(|(rank, (_, entry))| WalkTask {
            place: Place {
                dir: Arc::clone(&node),
                rank,
            },
            is_dir: entry.file_type().is_ok_and(|kind| kind.is_dir()),
            path: entry.path(),
        })
        .collect();
    listed
}
fn is_hidden(name: &OsStr, entry: &DirEntry) -> bool {
    if name.as_encoded_bytes().first() == Some(&b'.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // FILE_ATTRIBUTE_HIDDEN
        entry
            .metadata()
            .is_ok_and(|meta| meta.file_attributes() & 0x2 != 0)
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        false
    }
}

// 4. Path-ordered walk queue --------------------------------------------------
// - 경로순 최소 작업 우선, 예산이 찬 위치 뒤는 폐기 (분기 한정)
struct WalkTask {
    place: Place,
    path: PathBuf,
    is_dir: bool,
}
impl Ord for WalkTask {
    fn cmp(&self, other: &Self) -> cmp::Ordering {
        // BinaryHeap 최소 우선
        other.place.cmp(&self.place)
    }
}
impl PartialOrd for WalkTask {
    fn partial_cmp(&self, other: &Self) -> Option<cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for WalkTask {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}
impl Eq for WalkTask {}
struct HitRow {
    number: u64,
    is_match: bool,
    text: String,
}
struct FileHit {
    // 루트 기준 ./ 경로, 루트가 파일이면 없음
    heading: Option<String>,
    rows: Vec<HitRow>,
    match_lines: usize,
    // 헤딩·줄바꿈 포함
    bytes: usize,
}
// 작업 하나의 결과
#[derive(Default)]
struct TaskYield {
    children: Vec<WalkTask>,
    hit: Option<FileHit>,
    failed: Cell<bool>,
    searched: bool,
    skips: Vec<Skip>,
    counted: usize,
}
struct WalkQueue {
    tasks: BinaryHeap<WalkTask>,
    // 워커별 진행 위치
    running: Vec<Option<Place>>,
    idle: usize,
    hits: BTreeMap<Place, FileHit>,
    hit_matches: usize,
    hit_bytes: usize,
    // 예산이 차는 마지막 파일
    ceiling: Option<Place>,
    // 읽지 못한 첫 위치
    first_failure: Option<Place>,
    // 시간 초과로 끝내지 못한 첫 위치
    unfinished: Option<Place>,
    searched_files: usize,
    skips: Vec<Skip>,
    counted: usize,
}
struct SearchRun<'a> {
    spec: &'a SearchSpec,
    overrides: &'a Override,
    searchers: SearcherBuilder,
    queue: Mutex<WalkQueue>,
    wakeup: Condvar,
    // 예산 밖으로 밀린 워커 중단
    stops: Vec<AtomicBool>,
    timed_out: AtomicBool,
    handed_over: AtomicBool,
    saw_crlf: AtomicBool,
    // 표현 불가 기한은 무기한
    deadline: Option<Instant>,
    // notifications/cancelled 로 켜지는 요청 취소 플래그(응답은 버려지므로 결과 의미는 없다)
    cancel: Option<Arc<AtomicBool>>,
}
// panic 뒤 대기 워커 종료
struct PanicStop<'a>(&'a SearchRun<'a>);
impl Drop for PanicStop<'_> {
    fn drop(&mut self) {
        if !thread::panicking() {
            return;
        }
        self.0.timed_out.store(true, Ordering::Relaxed);
        // 확인과 대기 사이의 워커까지 깨우는 잠금
        let _queue = self.0.queue.lock().unwrap_or_else(PoisonError::into_inner);
        self.0.wakeup.notify_all();
    }
}
impl<'a> SearchRun<'a> {
    fn new(
        spec: &'a SearchSpec,
        overrides: &'a Override,
        deadline: Option<Instant>,
        tasks: Vec<WalkTask>,
    ) -> Self {
        let mut searchers = SearcherBuilder::new();
        searchers
            .line_number(true)
            .before_context(spec.before)
            .after_context(spec.after)
            .multi_line(spec.multiline)
            .invert_match(spec.invert_match)
            .binary_detection(BinaryDetection::quit(0))
            .encoding(spec.encoding.clone());
        Self {
            spec,
            overrides,
            searchers,
            queue: Mutex::new(WalkQueue {
                tasks: tasks.into(),
                running: vec![None],
                idle: 0,
                hits: BTreeMap::new(),
                hit_matches: 0,
                hit_bytes: 0,
                ceiling: None,
                first_failure: None,
                unfinished: None,
                searched_files: 0,
                skips: Vec::new(),
                counted: 0,
            }),
            wakeup: Condvar::new(),
            stops: vec![AtomicBool::new(false)],
            timed_out: AtomicBool::new(false),
            handed_over: AtomicBool::new(false),
            saw_crlf: AtomicBool::new(false),
            deadline,
            cancel: current_cancel_flag(),
        }
    }
    // 끝난 작업 반영 후 다음 작업 (전체 종료면 없음)
    fn advance(&self, worker: usize, finished: TaskYield) -> Option<WalkTask> {
        let mut guard = self.queue.lock().unwrap();
        let queue = &mut *guard;
        let place = queue.running[worker].take();

        // 1. 읽기 실패·건너뜀·파일 결과 반영
        queue.searched_files += usize::from(finished.searched);
        queue.counted += finished.counted;
        queue.skips.extend(finished.skips);
        if finished.failed.get()
            && queue
                .first_failure
                .as_ref()
                .is_none_or(|first| place.as_ref() < Some(first))
        {
            queue.first_failure = place.clone();
        }
        if self.timed_out.load(Ordering::Relaxed) {
            let first = queue.unfinished.take();
            queue.unfinished = first.into_iter().chain(place.clone()).min();
        }
        if let (Some(place), Some(hit)) = (place, finished.hit)
            && queue.ceiling.as_ref().is_none_or(|limit| place <= *limit)
        {
            queue.hit_matches += hit.match_lines;
            queue.hit_bytes += hit.bytes;
            queue.hits.insert(place, hit);
            self.lower_ceiling(queue);
        }

        // 2. 하위 작업 추가
        let woken = finished.children.len().saturating_sub(1).min(queue.idle);
        queue.tasks.extend(finished.children);
        for _ in 0..woken {
            self.wakeup.notify_one();
        }

        // 3. 다음 작업 선택
        loop {
            let queue = &mut *guard;
            let beyond = queue
                .tasks
                .peek()
                .zip(queue.ceiling.as_ref())
                .is_some_and(|(task, limit)| task.place > *limit);
            if beyond {
                queue.tasks.clear();
            }
            if queue.tasks.is_empty() && queue.running.iter().all(Option::is_none) {
                self.wakeup.notify_all();
                return None;
            }
            let expired = self.deadline.is_some_and(|limit| Instant::now() >= limit);
            if expired {
                self.timed_out.store(true, Ordering::Relaxed);
            }
            let cancelled = self
                .cancel
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Relaxed));
            if cancelled
                || self.timed_out.load(Ordering::Relaxed)
                || self.handed_over.load(Ordering::Relaxed)
            {
                let first = queue.unfinished.take();
                let next = queue.tasks.peek().map(|task| task.place.clone());
                queue.unfinished = first.into_iter().chain(next).min();
                queue.tasks.clear();
                self.wakeup.notify_all();
                return None;
            }
            if let Some(task) = queue.tasks.pop() {
                self.stops[worker].store(false, Ordering::Relaxed);
                queue.running[worker] = Some(task.place.clone());
                return Some(task);
            }
            queue.idle += 1;
            guard = self.wakeup.wait(guard).unwrap();
            guard.idle -= 1;
        }
    }
    // 예산을 채우는 최소 접두만 유지
    fn lower_ceiling(&self, queue: &mut WalkQueue) {
        let spec = self.spec;
        // Count 는 합계를 위해 끝까지 검색
        if spec.output == OutputMode::Count {
            return;
        }
        let filled =
            |matches: usize, bytes: usize| matches >= spec.max_results || bytes >= spec.byte_budget;
        if !filled(queue.hit_matches, queue.hit_bytes) {
            return;
        }
        while let Some(last) = queue.hits.last_entry() {
            let matches = queue.hit_matches - last.get().match_lines;
            let bytes = queue.hit_bytes - last.get().bytes;
            if !filled(matches, bytes) {
                queue.ceiling = Some(last.key().clone());
                break;
            }
            last.remove();
            queue.hit_matches = matches;
            queue.hit_bytes = bytes;
        }
        for (place, stop) in queue.running.iter().zip(&self.stops) {
            if place.is_some() && *place > queue.ceiling {
                stop.store(true, Ordering::Relaxed);
            }
        }
    }
    // 워커 1개: 작업이 없거나 단독 구간이 끝날 때까지 목록 확장·파일 검색
    fn work(
        &self,
        worker: usize,
        mut searcher: Searcher,
        matcher: &SearchMatcher,
        solo_until: Option<Instant>,
    ) {
        let _panic_stop = PanicStop(self);
        let mut finished = TaskYield::default();
        while let Some(task) = self.advance(worker, mem::take(&mut finished)) {
            let hands_over = solo_until.is_some_and(|limit| {
                Instant::now() >= limit
                    || (!task.is_dir
                        && std::fs::metadata(&task.path)
                            .is_ok_and(|meta| meta.len() > SOLO_FILE_BYTES))
            });
            if hands_over {
                let mut queue = self.queue.lock().unwrap();
                queue.running[worker] = None;
                queue.tasks.push(task);
                return;
            }
            if !task.is_dir {
                finished = self.search_file(task, &mut searcher, matcher, &self.stops[worker]);
                continue;
            }
            let parent = &task.place.dir;
            let mut key = Vec::with_capacity(parent.key.len() + 1);
            key.extend_from_slice(&parent.key);
            key.push(task.place.rank);
            let node = DirNode {
                key,
                rules: parent.rules.clone(),
                canonical_dir: parent
                    .canonical_dir
                    .as_ref()
                    .zip(task.path.file_name())
                    .map(|(base, name)| base.join(name)),
                opens: parent.opens,
            };
            finished = list_directory(&task.path, node, self.spec, self.overrides);
        }
    }
    // 파일 1개 검색 (전체 예산까지만 수집)
    fn search_file(
        &self,
        task: WalkTask,
        searcher: &mut Searcher,
        matcher: &SearchMatcher,
        stop: &AtomicBool,
    ) -> TaskYield {
        let spec = self.spec;
        let WalkTask { place, path, .. } = task;

        // 1. 검색 (BOM 없는 UTF-16과 NUL 이 섞인 글은 읽는 법을 바꿔 재검색)
        let decoder = LineDecoder::for_file(&path);
        let first_nul = Cell::new(None);
        let mut utf16_searcher: Option<Searcher> = None;
        let mut fills_gaps = false;
        let (search, sink) = loop {
            let mut sink = FileSink {
                rows: Vec::new(),
                match_lines: 0,
                match_room: spec.max_results,
                after_room: spec.after,
                after: 0,
                bytes: 0,
                byte_room: spec.byte_budget,
                max_columns: spec.max_columns,
                matcher,
                decoder: &decoder,
                deadline: self.deadline,
                timed_out: &self.timed_out,
                tick: 0,
                nul_at: None,
                multiline: spec.multiline,
                output: spec.output,
                count_only: spec.count_only || spec.output == OutputMode::Count,
            };
            let search = File::open(&path).and_then(|file| {
                let feed = TextFeed {
                    reader: NulGaps {
                        reader: SearchReader {
                            reader: file,
                            deadline: self.deadline,
                            timed_out: &self.timed_out,
                            done: stop,
                            cancel: self.cancel.as_deref(),
                        },
                        fills: fills_gaps,
                        in_gap: false,
                        passed: 0,
                        is_wide: false,
                        first_nul: &first_nul,
                    },
                    multiline: spec.multiline,
                    line_bytes: 0,
                    hand_over: spec.hands_over.then_some(&self.handed_over),
                    saw_crlf: spec.multiline.then_some(&self.saw_crlf),
                    korean: spec.korean.then(|| KoreanLines {
                        decoder: &decoder,
                        ready: Vec::new(),
                        taken: 0,
                        held: Vec::new(),
                        raw: false,
                    }),
                };
                let searcher = utf16_searcher.as_mut().unwrap_or(searcher);
                searcher.search_reader(matcher, feed, &mut sink)
            });
            let sniffs = utf16_searcher.is_none() && !fills_gaps && spec.encoding.is_none();
            // multiline 은 뒤쪽 NUL 을 알리지 않은 채 EUC-KR 변환만 멈춘다
            let is_cut = sink.nul_at.is_some() || (spec.multiline && spec.korean);
            let nul_at = first_nul
                .get()
                .filter(|_| sniffs && is_cut && search.is_ok());
            let verdict = nul_at.and_then(|offset| {
                let mut file = File::open(&path).ok()?;
                sniff_nul_at(&mut file, offset).ok()?
            });
            match verdict {
                Some(NulText::Utf16(encoding)) => {
                    let label = Encoding::new(encoding.name()).ok();
                    utf16_searcher = Some(self.searchers.clone().encoding(label).build());
                }
                Some(NulText::Gaps) => fills_gaps = true,
                None => break (search, sink),
            }
        };

        // 2. 끝까지 읽지 못한 이유
        let stopped = self.timed_out.load(Ordering::Relaxed)
            || self.handed_over.load(Ordering::Relaxed)
            || stop.load(Ordering::Relaxed);
        let mut finished = TaskYield::default();
        let reason = match (&search, sink.nul_at) {
            (Err(_), _) if stopped => None,
            (Err(error), _) if error.kind() == io::ErrorKind::FileTooLarge => {
                Some(SkipReason::TooLarge)
            }
            // 잠긴 파일 등은 부분 결과로 계속 (rg 종료코드 2 대응)
            (Err(_), _) => Some(SkipReason::Unreadable),
            (Ok(()), Some(offset)) if offset < SNIFF_BYTES as u64 && sink.match_lines == 0 => {
                Some(SkipReason::Binary)
            }
            (Ok(()), Some(_)) => Some(SkipReason::CutAtNul),
            (Ok(()), None) => None,
        };
        finished.searched = reason != Some(SkipReason::Unreadable);
        finished.counted = sink.match_lines;
        finished.failed.set(matches!(
            reason,
            Some(SkipReason::Unreadable | SkipReason::TooLarge)
        ));
        finished.skips.extend(reason.map(|reason| Skip {
            place,
            reason,
            path: path.clone(),
            is_dir: false,
        }));

        // 3. 중단 전 수집분 없음
        if spec.count_only || sink.match_lines == 0 {
            return finished;
        }

        // 4. 헤딩 (파일 루트는 응답의 항목 줄이 파일 이름)
        let below = path.strip_prefix(&spec.root).unwrap_or(&path);
        let is_file_root = below.as_os_str().is_empty();
        let mut name = if is_file_root {
            path.display().to_string()
        } else {
            format!("./{}", below.display())
        };
        if spec.slash_headings {
            name = name.replace('\\', "/");
        }
        let heading = (!is_file_root).then(|| name.clone());

        // 5. 파일마다 한 줄인 방식
        let summary = match spec.output {
            OutputMode::Content | OutputMode::OnlyMatching => None,
            OutputMode::FilesWithMatches => Some(name),
            OutputMode::Count if is_file_root => Some(sink.match_lines.to_string()),
            OutputMode::Count => Some(format!("{name}:{}", sink.match_lines)),
        };
        if let Some(text) = summary {
            finished.hit = Some(FileHit {
                heading: None,
                bytes: text.len() + 1,
                match_lines: 1,
                rows: vec![HitRow {
                    number: 0,
                    is_match: true,
                    text,
                }],
            });
            return finished;
        }

        // 6. 줄을 보이는 방식
        let heading_bytes = heading.as_ref().map_or(0, |line| line.len() + 1);
        finished.hit = Some(FileHit {
            bytes: heading_bytes + sink.bytes,
            rows: sink.rows,
            match_lines: sink.match_lines,
            heading,
        });
        finished
    }
    // 작업 전부 실행: 단독 구간 뒤 남은 작업만 병렬 (threads 0은 트리 크기로 결정)
    fn drain(&mut self, matcher: &SearchMatcher, solo: Option<Duration>, threads: usize) {
        // 1. 호출 스레드 단독 구간 (이른 종료면 스레드 기동 없음)
        let solo_until = solo.map(|limit| Instant::now() + limit);
        self.work(0, self.searchers.build(), matcher, solo_until);

        // 2. 남은 작업 병렬 실행
        let queue = self.queue.get_mut().unwrap();
        if queue.tasks.is_empty() {
            return;
        }
        let skip = ProbeSkip {
            include_hidden: self.spec.include_hidden,
            default_excludes: self.spec.default_excludes,
        };
        let threads = match threads {
            0 => search_threads(&self.spec.root, skip, WalkWorkload::ContentScan),
            fixed => fixed,
        };
        queue.running.resize(threads, None);
        self.stops.resize_with(threads, || AtomicBool::new(false));
        let run = &*self;
        thread::scope(|scope| {
            for worker in 1..threads {
                let matcher = matcher.clone();
                scope.spawn(move || run.work(worker, run.searchers.build(), &matcher, None));
            }
            run.work(0, run.searchers.build(), matcher, None);
        });
    }
}

// 5. Search run ---------------------------------------------------------------
// filePattern은 rg --glob, excludePatterns는 fd --exclude와 같은 overrides (뒤 규칙 우선)
fn build_overrides(spec: &SearchSpec) -> Result<Override, String> {
    let mut globs = OverrideBuilder::new(&spec.root);
    for glob in &spec.file_globs {
        globs
            .add(glob)
            .map_err(|error| format!("Invalid filePattern glob '{glob}': {error}"))?;
    }
    for glob in &spec.exclude_globs {
        globs
            .add(&format!("!{}", glob.trim_start_matches('!')))
            .map_err(|error| format!("Invalid excludePatterns glob '{glob}': {error}"))?;
    }
    globs.build().map_err(|error| error.to_string())
}
pub(super) fn run_native_search(
    spec: &SearchSpec,
    matcher: &SearchMatcher,
) -> Result<NativeOutcome, String> {
    let overrides = build_overrides(spec)?;
    let deadline = Instant::now().checked_add(Duration::from_millis(spec.timeout_ms));

    // 1. 루트 작업 등록
    let file_root = std::fs::metadata(&spec.root).is_ok_and(|meta| meta.is_file());
    let root_failed = Cell::new(false);
    let root = if file_root {
        let node = DirNode {
            key: Vec::new(),
            rules: None,
            canonical_dir: None,
            opens: Opens::default(),
        };
        TaskYield {
            children: vec![WalkTask {
                place: Place {
                    dir: Arc::new(node),
                    rank: 0,
                },
                path: spec.root.clone(),
                is_dir: false,
            }],
            ..TaskYield::default()
        }
    } else {
        let node = root_node(spec, &root_failed);
        list_directory(&spec.root, node, spec, &overrides)
    };
    let root_failed = root_failed.get() || root.failed.get();

    // 2. 실행
    let mut run = SearchRun::new(spec, &overrides, deadline, root.children);
    let solo = (!file_root).then_some(Duration::from_micros(SOLO_LIMIT_US));
    run.drain(matcher, solo, 0);

    // 3. 경로순 예산 절단
    let mut queue = run.queue.into_inner().unwrap();
    // 상한 뒤 읽기 실패·건너뜀은 결과와 무관
    let ceiling = queue.ceiling.take();
    let partial = root_failed
        || queue
            .first_failure
            .is_some_and(|failure| ceiling.as_ref().is_none_or(|limit| failure <= *limit));
    let mut skips = root.skips;
    skips.append(&mut queue.skips);
    skips.retain(|skip| ceiling.as_ref().is_none_or(|limit| skip.place <= *limit));
    let hit_files = queue.hits.len();
    let mut lines = Vec::new();
    let mut match_lines = 0;
    let mut limit_reached = false;
    let mut bytes_full = false;
    let mut match_room = spec.max_results;
    let mut byte_room = spec.byte_budget;
    for hit in queue.hits.into_values() {
        bytes_full = hit.bytes >= byte_room;
        limit_reached = hit.match_lines >= match_room || bytes_full;
        let mut used = hit.heading.as_ref().map_or(0, |line| line.len() + 1);
        let mut kept = 0;
        let mut matched = 0;
        let mut last_match = 0;
        for row in &hit.rows {
            used += row.text.len() + 1;
            // 마지막 매치 뒤는 뒤쪽 컨텍스트만
            let trails = !row.is_match && row.number - last_match <= spec.after as u64;
            if used > byte_room || (matched == match_room && !trails) {
                break;
            }
            if row.is_match {
                matched += 1;
                last_match = row.number;
            }
            kept += 1;
        }
        // Emit the heading once per file run (rg --heading style).
        if matched > 0 {
            lines.extend(hit.heading);
            lines.extend(hit.rows.into_iter().take(kept).map(|row| row.text));
        }
        match_lines += matched;
        if limit_reached {
            break;
        }
        match_room -= matched;
        byte_room -= hit.bytes;
    }
    Ok(NativeOutcome {
        lines,
        match_lines,
        hit_files,
        timed_out: run.timed_out.into_inner(),
        partial,
        limit_reached,
        bytes_full,
        handed_over: run.handed_over.into_inner(),
        searched_files: queue.searched_files,
        saw_crlf: run.saw_crlf.into_inner(),
        skips,
        counted: queue.counted,
        deadline,
    })
}
// 상한으로 멈춘 검색의 매치 줄 재집계 (true: 정확, false: 하한)
// - 행을 쌓지 않고, 재집계 시간과 호출 기한 중 이른 쪽에서 중단
pub(super) fn count_matches(
    spec: &SearchSpec,
    matcher: &SearchMatcher,
    deadline: Option<Instant>,
    heavy_repeats: bool,
) -> Result<(usize, bool), String> {
    let limit = Instant::now() + Duration::from_millis(COUNT_LIMIT_MS);
    let limit = deadline.map_or(limit, |end| end.min(limit));
    let left = limit.saturating_duration_since(Instant::now());
    let count_spec = SearchSpec {
        before: 0,
        after: 0,
        max_results: usize::MAX,
        byte_budget: usize::MAX,
        timeout_ms: u64::try_from(left.as_millis()).unwrap_or(u64::MAX),
        hands_over: heavy_repeats,
        count_only: true,
        ..spec.clone()
    };
    let outcome = run_native_search(&count_spec, matcher)?;
    let stopped = outcome.timed_out || outcome.handed_over || outcome.partial;
    Ok((outcome.counted, !stopped && Instant::now() < limit))
}

// 5-1. Skip report ------------------------------------------------------------
pub(super) struct SkipGroup {
    pub(super) reason: SkipReason,
    pub(super) count: usize,
    // 루트 기준 앞 2개
    pub(super) names: Vec<String>,
    // 다시 확인해 찾은 매치 줄과 항목
    pub(super) found: usize,
    pub(super) found_in: Vec<String>,
    // 걸러낸 항목을 끝까지 확인
    pub(super) complete: bool,
}
// - looks: 결과 0건이면 걸러낸 항목만 짧은 예산으로 검색
pub(super) fn report_skips(
    spec: &SearchSpec,
    matcher: &SearchMatcher,
    outcome: NativeOutcome,
    looks: bool,
) -> Result<Vec<SkipGroup>, String> {
    let mut skips = outcome.skips;
    skips.sort_by(|left, right| {
        let order = left.reason.cmp(&right.reason);
        order.then_with(|| left.path.cmp(&right.path))
    });
    let name_skip = |skip: &Skip| {
        let relative = skip.path.strip_prefix(&spec.root).unwrap_or(&skip.path);
        let shown = if relative.as_os_str().is_empty() {
            Path::new(skip.path.file_name().unwrap_or(skip.path.as_os_str()))
        } else {
            relative
        };
        shown.to_string_lossy().replace('\\', "/")
    };

    // 1. 이유별 묶음
    let mut groups: Vec<SkipGroup> = Vec::new();
    for skip in &skips {
        if groups
            .last()
            .is_none_or(|group| group.reason != skip.reason)
        {
            groups.push(SkipGroup {
                reason: skip.reason,
                count: 0,
                names: Vec::new(),
                found: 0,
                found_in: Vec::new(),
                complete: false,
            });
        }
        let Some(group) = groups.last_mut() else {
            continue;
        };
        group.count += 1;
        if group.names.len() < 2 {
            group.names.push(name_skip(skip));
        }
    }

    // 2. 걸러낸 항목 검색 (옵션이 적게 필요한 것부터)
    let seeds: Vec<WalkTask> = (0..)
        .zip(&skips)
        .filter_map(|(rank, skip)| {
            let SkipReason::Filtered(opens) = skip.reason else {
                return None;
            };
            let parent = &skip.place.dir;
            let node = DirNode {
                key: Vec::new(),
                rules: parent.rules.clone().filter(|_| !opens.gitignore),
                canonical_dir: parent.canonical_dir.clone().filter(|_| !opens.gitignore),
                opens,
            };
            Some(WalkTask {
                place: Place {
                    dir: Arc::new(node),
                    rank,
                },
                path: skip.path.clone(),
                is_dir: skip.is_dir,
            })
        })
        .collect();
    if !looks || seeds.is_empty() {
        return Ok(groups);
    }
    let look = SearchSpec {
        before: 0,
        after: 0,
        max_results: LOOK_MATCHES,
        byte_budget: usize::MAX,
        hands_over: false,
        output: OutputMode::Content,
        ..spec.clone()
    };
    let overrides = build_overrides(spec)?;
    let limit = Instant::now() + Duration::from_millis(LOOK_LIMIT_MS);
    let deadline = outcome.deadline.map_or(limit, |end| end.min(limit));
    let mut run = SearchRun::new(&look, &overrides, Some(deadline), seeds);
    let threads = available_parallelism().clamp(2, 12);
    run.drain(matcher, Some(Duration::from_micros(SOLO_LIMIT_US)), threads);

    // 3. 찾은 곳 집계
    let queue = run.queue.into_inner().unwrap();
    let seed_of = |place: &Place| *place.dir.key.first().unwrap_or(&place.rank) as usize;
    let cuts = [queue.unfinished, queue.ceiling, queue.first_failure];
    let checked = cuts.iter().flatten().map(seed_of).min();
    let mut end = 0;
    for group in &mut groups {
        end += group.count;
        group.complete = checked.is_none_or(|limit| end <= limit);
    }
    for (place, hit) in queue.hits {
        let skip = &skips[seed_of(&place)];
        let Some(group) = groups.iter_mut().find(|group| group.reason == skip.reason) else {
            continue;
        };
        group.found += hit.match_lines;
        let name = name_skip(skip);
        if !group.found_in.contains(&name) {
            group.found_in.push(name);
        }
    }
    Ok(groups)
}

// 6. Reader cancellation and line sink ----------------------------------------
// Search read cancellation
struct SearchReader<'a, R> {
    reader: R,
    deadline: Option<Instant>,
    timed_out: &'a AtomicBool,
    done: &'a AtomicBool,
    cancel: Option<&'a AtomicBool>,
}
impl<R: Read> Read for SearchReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // 취소는 EOF 로 끊는다: 응답을 보내지 않으므로 부분 결과의 의미는 없고 CPU 만 돌려받는다.
        if buffer.is_empty()
            || self.done.load(Ordering::Relaxed)
            || self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
        {
            return Ok(0);
        }
        if self.timed_out.load(Ordering::Relaxed)
            || self.deadline.is_some_and(|limit| Instant::now() >= limit)
        {
            self.timed_out.store(true, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "search time budget exceeded",
            ));
        }
        let chunk_len = buffer.len().min(64 * 1024);
        let read_bytes = self.reader.read(&mut buffer[..chunk_len])?;
        if self.deadline.is_some_and(|limit| Instant::now() >= limit) {
            self.timed_out.store(true, Ordering::Relaxed);
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "search time budget exceeded",
            ));
        }
        Ok(read_bytes)
    }
}
// NUL 구간 하나를 공백 하나로 (줄 번호 유지)
struct NulGaps<'a, R> {
    reader: R,
    fills: bool,
    in_gap: bool,
    // 읽은 원본 바이트 수와 EUC-KR 변환 전의 첫 NUL 위치
    passed: u64,
    is_wide: bool,
    first_nul: &'a Cell<Option<u64>>,
}
impl<R: Read> Read for NulGaps<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        loop {
            let filled = self.reader.read(buffer)?;
            if self.passed == 0 {
                self.is_wide = has_utf16_bom(&buffer[..filled]);
            }
            if !self.is_wide && self.first_nul.get().is_none() {
                let found = memchr::memchr(0, &buffer[..filled]);
                self.first_nul
                    .set(found.map(|index| self.passed + index as u64));
            }
            self.passed += filled as u64;
            if !self.fills || filled == 0 {
                return Ok(filled);
            }
            let mut kept = 0;
            for index in 0..filled {
                let is_nul = buffer[index] == 0;
                if !(is_nul && self.in_gap) {
                    buffer[kept] = if is_nul { b' ' } else { buffer[index] };
                    kept += 1;
                }
                self.in_gap = is_nul;
            }
            if kept > 0 {
                return Ok(kept);
            }
        }
    }
}
// 검색 본문 공급: 줄 길이 상한, CRLF 감지, EUC-KR 변환
struct TextFeed<'a, R> {
    reader: R,
    multiline: bool,
    // 끝나지 않은 줄 길이 (multiline은 파일)
    line_bytes: usize,
    hand_over: Option<&'a AtomicBool>,
    saw_crlf: Option<&'a AtomicBool>,
    korean: Option<KoreanLines<'a>>,
}
impl<R: Read> Read for TextFeed<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let filled = match &mut self.korean {
            Some(lines) => lines.fill(&mut self.reader, buffer)?,
            None => self.reader.read(buffer)?,
        };
        let fresh = &buffer[..filled];
        if let Some(flag) = self.saw_crlf
            && !flag.load(Ordering::Relaxed)
            && memchr::memmem::find(fresh, b"\r\n").is_some()
        {
            flag.store(true, Ordering::Relaxed);
        }
        self.line_bytes = match memchr::memrchr(b'\n', fresh) {
            Some(last) if !self.multiline => filled - last - 1,
            _ => self.line_bytes + filled,
        };

        // 격리 전환
        if let Some(flag) = self.hand_over
            && self.line_bytes > HAND_OVER_BYTES
        {
            flag.store(true, Ordering::Relaxed);
            return Err(io::Error::other("search moves to the isolated worker"));
        }

        // 메모리 상한
        if self.line_bytes > LINE_LIMIT_BYTES {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        Ok(filled)
    }
}
// EUC-KR 줄만 UTF-8로 변환 (표시와 같은 판정)
struct KoreanLines<'a> {
    decoder: &'a LineDecoder<'a>,
    ready: Vec<u8>,
    taken: usize,
    // 줄이나 글자가 끝나지 않은 뒷부분
    held: Vec<u8>,
    // UTF-16·이진은 원문 그대로
    raw: bool,
}
impl KoreanLines<'_> {
    fn fill<R: Read>(&mut self, reader: &mut R, buffer: &mut [u8]) -> io::Result<usize> {
        while self.taken == self.ready.len() {
            if self.raw {
                return reader.read(buffer);
            }

            // 1. 유효 UTF-8은 복사 없이 통과
            if self.held.is_empty() {
                let filled = reader.read(buffer)?;
                let valid = match std::str::from_utf8(&buffer[..filled]) {
                    Ok(_) => filled,
                    Err(error) if error.error_len().is_none() => error.valid_up_to(),
                    Err(_) => 0,
                };
                self.held.extend_from_slice(&buffer[valid..filled]);
                if valid > 0 || filled == 0 {
                    return Ok(valid);
                }
            }

            // 2. 다음 조각
            self.taken = 0;
            self.ready.clear();
            mem::swap(&mut self.ready, &mut self.held);
            let start = self.ready.len();
            self.ready.resize(start + 64 * 1024, 0);
            let read_bytes = reader.read(&mut self.ready[start..])?;
            self.ready.truncate(start + read_bytes);
            let ends = read_bytes == 0;
            if self.ready.is_empty() {
                return Ok(0);
            }
            if has_utf16_bom(&self.ready) || memchr::memchr(0, &self.ready).is_some() {
                self.raw = true;
                break;
            }

            // 3. 이어 붙인 뒤 유효 UTF-8 (끝에서 잘린 글자는 보류)
            let Err(error) = std::str::from_utf8(&self.ready) else {
                break;
            };
            if error.error_len().is_none() && !ends {
                self.held = self.ready.split_off(error.valid_up_to());
                continue;
            }

            // 4. 줄 단위 변환 (끝나지 않은 줄은 1MB까지 보류)
            let cut = match memchr::memrchr(b'\n', &self.ready) {
                _ if ends => self.ready.len(),
                Some(last) => last + 1,
                None if self.ready.len() < 1024 * 1024 => 0,
                None => self.ready.len(),
            };
            self.held = self.ready.split_off(cut);
            let mut text = Vec::with_capacity(self.ready.len() * 3 / 2);
            for line in self.ready.split_inclusive(|byte| *byte == b'\n') {
                match self.decoder.decode(line) {
                    (decoded, true) => text.extend_from_slice(decoded.as_bytes()),
                    _ => text.extend_from_slice(line),
                }
            }
            self.ready = text;
        }
        let ready = &self.ready[self.taken..];
        let filled = ready.len().min(buffer.len());
        buffer[..filled].copy_from_slice(&ready[..filled]);
        self.taken += filled;
        Ok(filled)
    }
}
// 파일 1개 분량의 매치/컨텍스트를 "N:text" / "N-text"로 수집하는 sink.
struct FileSink<'a> {
    rows: Vec<HitRow>,
    match_lines: usize,
    match_room: usize,
    after_room: usize,
    // 직전 매치 이후 컨텍스트 줄 수
    after: usize,
    bytes: usize,
    byte_room: usize,
    max_columns: usize,
    matcher: &'a SearchMatcher,
    decoder: &'a LineDecoder<'a>,
    deadline: Option<Instant>,
    timed_out: &'a AtomicBool,
    tick: u32,
    // 검색이 멈춘 NUL 위치
    nul_at: Option<u64>,
    multiline: bool,
    output: OutputMode,
    count_only: bool,
}
impl FileSink<'_> {
    fn push_line(
        &mut self,
        number: Option<u64>,
        is_match: bool,
        bytes: &[u8],
    ) -> Result<bool, std::io::Error> {
        // 시계 호출은 64회에 1회만: 핫루프에서 Instant::now()가 줄당 비용을 지배하지 않게.
        self.tick = self.tick.wrapping_add(1);
        if self.tick & 63 == 0 && self.deadline.is_some_and(|limit| Instant::now() >= limit) {
            self.timed_out.store(true, Ordering::Relaxed);
            return Ok(false);
        }
        // 파일 이름만 필요하면 첫 매치에서 끝
        if self.output == OutputMode::FilesWithMatches {
            self.match_lines = 1;
            return Ok(false);
        }
        if self.output == OutputMode::OnlyMatching {
            return Ok(self.push_matched_parts(number.unwrap_or(0), bytes));
        }
        // 재집계는 줄 수만 (context 0 이라 매치만 도착)
        if self.count_only {
            let body = bytes.strip_suffix(b"\n").unwrap_or(bytes);
            self.match_lines += 1 + memchr::memchr_iter(b'\n', body).count();
            return Ok(true);
        }
        // 비UTF-8 줄 EUC-KR 디코딩
        let (text, _) = self.decoder.decode(bytes);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        // multiline 매치는 한 SinkMatch에 여러 줄이 실려 온다: 줄별로 실제 줄번호를 잇는다.
        for (number, searched) in (number.unwrap_or(0)..).zip(text.split('\n')) {
            // 상한 뒤 매치는 뒤쪽 컨텍스트도 종료
            if is_match && self.match_lines >= self.match_room {
                return Ok(false);
            }
            let line = searched.trim_end_matches('\r');
            // 응답을 혼자 채우는 줄은 기본 폭으로 절단
            let width = if line.len() > self.byte_room / 2 {
                self.max_columns.min(super::DEFAULT_MAX_COLUMNS)
            } else {
                self.max_columns
            };
            let line = clip_line(line, is_match.then_some(searched), self.matcher, width);
            let sep = if is_match { ':' } else { '-' };
            let text = format!("{number}{sep}{line}");
            self.bytes += text.len() + 1;
            self.rows.push(HitRow {
                number,
                is_match,
                text,
            });
            if is_match {
                self.match_lines += 1;
                self.after = 0;
            } else {
                self.after += 1;
            }
            if self.bytes >= self.byte_room {
                return Ok(false);
            }
        }
        Ok(self.match_lines < self.match_room || self.after < self.after_room)
    }
    // 일치한 부분마다 한 행 (빈 일치 제외, false: 상한 도달)
    fn push_matched_parts(&mut self, number: u64, bytes: &[u8]) -> bool {
        // 1. 표시되는 글에서 일치 위치 (줄 단위 검색은 줄 끝 제외)
        let (text, _) = self.decoder.decode(bytes);
        let text = match text.strip_suffix('\n') {
            Some(line) if !self.multiline => line,
            _ => &text,
        };
        let mut spots = Vec::new();
        // NoError: 실패하지 않는 엔진
        let _ = self.matcher.find_iter(text.as_bytes(), |spot| {
            spots.push(spot);
            true
        });
        spots.retain(|spot| !spot.is_empty());
        if self.count_only {
            self.match_lines += spots.len();
            return true;
        }

        // 2. 줄 번호와 함께 수집 (여러 줄 일치는 줄마다 번호)
        for spot in spots {
            if self.match_lines >= self.match_room {
                return false;
            }
            let Some(part) = text.get(spot.start()..spot.end()) else {
                continue;
            };
            let above = memchr::memchr_iter(b'\n', &text.as_bytes()[..spot.start()]).count();
            let first = number + above as u64;
            let part = part.strip_suffix('\n').unwrap_or(part);
            let rows: Vec<String> = (first..)
                .zip(part.split('\n'))
                .map(|(number, line)| self.format_part(number, line))
                .collect();
            let row = rows.join("\n");
            self.bytes += row.len() + 1;
            self.rows.push(HitRow {
                number: first,
                is_match: true,
                text: row,
            });
            self.match_lines += 1;
            if self.bytes >= self.byte_room {
                return false;
            }
        }
        self.match_lines < self.match_room
    }
    fn format_part(&self, number: u64, line: &str) -> String {
        // 응답을 혼자 채우는 일치는 기본 폭으로 절단
        let width = if line.len() > self.byte_room / 2 {
            self.max_columns.min(super::DEFAULT_MAX_COLUMNS)
        } else {
            self.max_columns
        };
        let line = clip_line(line.trim_end_matches('\r'), None, self.matcher, width);
        format!("{number}:{line}")
    }
}
// 긴 줄 매치 주변 절단
fn clip_line<'a>(
    line: &'a str,
    searched: Option<&str>,
    matcher: &SearchMatcher,
    max_columns: usize,
) -> Cow<'a, str> {
    if line.len() <= max_columns {
        return Cow::Borrowed(line);
    }
    let total_chars = line.chars().count();
    if total_chars <= max_columns {
        return Cow::Borrowed(line);
    }
    let match_byte = searched
        .and_then(|text| matcher.find_at(text.as_bytes(), 0).ok().flatten())
        .map_or(0, |found| found.start());
    let match_char = line
        .char_indices()
        .take_while(|(index, _)| *index < match_byte)
        .count();
    let start_char = match_char
        .saturating_sub(max_columns / 4)
        .min(total_chars - max_columns);
    let window: String = line.chars().skip(start_char).take(max_columns).collect();
    let lead = if start_char > 0 { "…" } else { "" };
    let tail = if start_char + max_columns < total_chars {
        "…"
    } else {
        ""
    };
    Cow::Owned(format!(
        "{lead}{window}{tail} [line clipped: {total_chars} chars]"
    ))
}
impl Sink for FileSink<'_> {
    type Error = std::io::Error;
    fn matched(
        &mut self,
        _searcher: &Searcher,
        mat: &SinkMatch<'_>,
    ) -> Result<bool, std::io::Error> {
        self.push_line(mat.line_number(), true, mat.bytes())
    }
    fn context(
        &mut self,
        _searcher: &Searcher,
        ctx: &SinkContext<'_>,
    ) -> Result<bool, std::io::Error> {
        // 다음 매치의 앞쪽 컨텍스트
        if self.match_lines >= self.match_room && *ctx.kind() == SinkContextKind::Before {
            return Ok(false);
        }
        self.push_line(ctx.line_number(), false, ctx.bytes())
    }
    fn finish(&mut self, _searcher: &Searcher, end: &SinkFinish) -> Result<(), std::io::Error> {
        self.nul_at = end.binary_byte_offset();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::DEFAULT_MAX_COLUMNS;
    use super::super::matcher::RegexAdapter;
    use super::*;

    const NO_SKIP: ProbeSkip = ProbeSkip {
        include_hidden: false,
        default_excludes: true,
    };

    fn probe_tree(prefix: &str, files: usize) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "{prefix}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        for index in 0..files {
            std::fs::write(dir.join(format!("f{index}.txt")), "x").unwrap();
        }
        dir
    }

    // 프로브가 2ms 시간 상한에 걸리면(백신·병렬 테스트 부하) "큰 트리"로 판정하는 것이 계약이라 그 값도 허용한다.
    #[test]
    fn small_tree_scans_on_one_thread() {
        let dir = probe_tree("rfm-threads-small", 10);
        let large = available_parallelism().clamp(2, 12);
        let threads = search_threads(&dir, NO_SKIP, WalkWorkload::ContentScan);
        assert!(threads == 1 || threads == large, "{threads}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn mid_tree_content_scan_uses_mid_threads() {
        let dir = probe_tree("rfm-threads-mid", 60);
        let large = available_parallelism().clamp(2, 12);
        let mid = available_parallelism().min(WALK_MID_THREADS);
        let content = search_threads(&dir, NO_SKIP, WalkWorkload::ContentScan);
        assert!(content == mid || content == large, "{content}");
        let names = search_threads(&dir, NO_SKIP, WalkWorkload::NameScan);
        assert!(names == 1 || names == large, "{names}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn large_tree_uses_full_parallelism() {
        let dir = probe_tree("rfm-threads-large", 300);
        let expected = available_parallelism().clamp(2, 12);
        assert_eq!(
            search_threads(&dir, NO_SKIP, WalkWorkload::ContentScan),
            expected
        );
        assert_eq!(
            search_threads(&dir, NO_SKIP, WalkWorkload::NameScan),
            expected
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probe_skips_hidden_and_heavy_directories() {
        let dir = probe_tree("rfm-threads-skip", 0);
        for name in [".hidden", "node_modules", "target"] {
            let heavy = dir.join(name);
            std::fs::create_dir_all(&heavy).unwrap();
            for index in 0..30 {
                std::fs::write(heavy.join(format!("f{index}.txt")), "x").unwrap();
            }
        }
        // 스킵 실패면 93, 시간 상한이면 WALK_PROBE_ENTRIES
        let count = walk_entry_probe(&dir, NO_SKIP);
        assert!(count == 3 || count == WALK_PROBE_ENTRIES, "{count}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn stop_search_without_matches_at_deadline() {
        struct SlowSource;
        impl Read for SlowSource {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_millis(20));
                buffer.fill(b'x');
                Ok(buffer.len())
            }
        }
        let matcher = SearchMatcher::Linear(RegexAdapter {
            regex: regex::bytes::Regex::new("needle").unwrap(),
            hides_cr: true,
            line_bound: false,
        });
        let timed_out = AtomicBool::new(false);
        let done = AtomicBool::new(false);
        let deadline = Instant::now().checked_add(Duration::from_millis(5));
        let reader = SearchReader {
            reader: SlowSource,
            deadline,
            timed_out: &timed_out,
            done: &done,
            cancel: None,
        };
        let mut sink = FileSink {
            rows: Vec::new(),
            match_lines: 0,
            match_room: 10,
            after_room: 0,
            after: 0,
            bytes: 0,
            byte_room: usize::MAX,
            max_columns: DEFAULT_MAX_COLUMNS,
            matcher: &matcher,
            decoder: &LineDecoder::for_bytes(b""),
            deadline,
            timed_out: &timed_out,
            tick: 0,
            nul_at: None,
            multiline: false,
            output: OutputMode::Content,
            count_only: false,
        };
        let failure = SearcherBuilder::new()
            .build()
            .search_reader(&matcher, reader, &mut sink)
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::TimedOut);
        assert!(timed_out.load(Ordering::Relaxed));
        assert!(sink.rows.is_empty());
    }

    #[test]
    fn unrepresentable_deadline_searches_without_time_limit() {
        let matcher = SearchMatcher::Linear(RegexAdapter {
            regex: regex::bytes::Regex::new("needle").unwrap(),
            hides_cr: true,
            line_bound: false,
        });
        let timed_out = AtomicBool::new(false);
        let done = AtomicBool::new(false);
        let deadline = Instant::now().checked_add(Duration::MAX);
        assert!(deadline.is_none());
        let reader = SearchReader {
            reader: io::Cursor::new("hay\n".repeat(200) + "needle\n"),
            deadline,
            timed_out: &timed_out,
            done: &done,
            cancel: None,
        };
        let mut sink = FileSink {
            rows: Vec::new(),
            match_lines: 0,
            match_room: 10,
            after_room: 0,
            after: 0,
            bytes: 0,
            byte_room: usize::MAX,
            max_columns: DEFAULT_MAX_COLUMNS,
            matcher: &matcher,
            decoder: &LineDecoder::for_bytes(b""),
            deadline,
            timed_out: &timed_out,
            tick: 0,
            nul_at: None,
            multiline: false,
            output: OutputMode::Content,
            count_only: false,
        };
        SearcherBuilder::new()
            .line_number(true)
            .build()
            .search_reader(&matcher, reader, &mut sink)
            .unwrap();
        assert!(!timed_out.load(Ordering::Relaxed));
        let rows: Vec<&str> = sink.rows.iter().map(|row| row.text.as_str()).collect();
        assert_eq!(rows, ["201:needle"]);
    }

    // panic한 워커가 남긴 대기 워커
    #[test]
    fn panicking_worker_releases_the_waiting_ones() {
        let spec: &'static SearchSpec = Box::leak(Box::new(SearchSpec {
            root: std::env::temp_dir(),
            include_hidden: false,
            respect_ignore: false,
            file_globs: Vec::new(),
            exclude_globs: Vec::new(),
            default_excludes: true,
            before: 0,
            after: 0,
            max_results: 10,
            max_columns: DEFAULT_MAX_COLUMNS,
            byte_budget: usize::MAX,
            timeout_ms: 60_000,
            multiline: false,
            invert_match: false,
            output: OutputMode::Content,
            encoding: None,
            korean: false,
            hands_over: false,
            count_only: false,
            slash_headings: false,
        }));
        let overrides: &'static Override = Box::leak(Box::new(Override::empty()));
        let node = DirNode {
            key: Vec::new(),
            rules: None,
            canonical_dir: None,
            opens: Opens::default(),
        };
        let place = Place {
            dir: Arc::new(node),
            rank: 0,
        };
        let task = WalkTask {
            place,
            path: std::env::temp_dir(),
            is_dir: true,
        };
        let mut run = SearchRun::new(spec, overrides, None, vec![task]);
        run.queue.get_mut().unwrap().running.resize(2, None);
        run.stops.push(AtomicBool::new(false));
        let run: &'static SearchRun<'static> = Box::leak(Box::new(run));
        let start_worker = |worker: usize| {
            std::thread::spawn(move || {
                let matcher = SearchMatcher::Linear(RegexAdapter {
                    regex: regex::bytes::Regex::new("needle").unwrap(),
                    hides_cr: true,
                    line_bound: false,
                });
                run.work(worker, run.searchers.build(), &matcher, None);
            })
        };

        // 1. 워커 0 작업 중 워커 1 대기
        assert!(run.advance(0, TaskYield::default()).is_some());
        let waiting = start_worker(1);
        while run.queue.lock().unwrap().idle == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }

        // 2. 잠금을 쥔 워커의 panic
        assert!(start_worker(9).join().is_err());
        let started = Instant::now();
        while !waiting.is_finished() {
            assert!(started.elapsed() < Duration::from_secs(5), "worker hangs");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn stop_reader_after_global_match_cap() {
        let timed_out = AtomicBool::new(false);
        let done = AtomicBool::new(true);
        let mut reader = SearchReader {
            reader: io::Cursor::new(b"needle"),
            deadline: Instant::now().checked_add(Duration::from_secs(1)),
            timed_out: &timed_out,
            done: &done,
            cancel: None,
        };
        assert_eq!(reader.read(&mut [0u8; 16]).unwrap(), 0);
        assert!(!timed_out.load(Ordering::Relaxed));
    }

    #[test]
    fn cancelled_reader_stops_at_next_chunk() {
        let timed_out = AtomicBool::new(false);
        let done = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        let mut reader = SearchReader {
            reader: io::Cursor::new("hay\n".repeat(100)),
            deadline: Instant::now().checked_add(Duration::from_secs(1)),
            timed_out: &timed_out,
            done: &done,
            cancel: Some(&cancel),
        };
        assert!(reader.read(&mut [0u8; 16]).unwrap() > 0);
        cancel.store(true, Ordering::Relaxed);
        assert_eq!(reader.read(&mut [0u8; 16]).unwrap(), 0);
        assert!(!timed_out.load(Ordering::Relaxed));
    }

    #[test]
    fn endless_line_stops_at_the_memory_limit() {
        let mut feed = TextFeed {
            reader: io::repeat(b'x'),
            multiline: false,
            line_bytes: 0,
            hand_over: None,
            saw_crlf: None,
            korean: None,
        };
        let mut buffer = vec![0u8; 1024 * 1024];
        let mut total = 0;
        let failure = loop {
            match feed.read(&mut buffer) {
                Ok(filled) => total += filled,
                Err(error) => break error,
            }
        };
        assert_eq!(failure.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(total, LINE_LIMIT_BYTES);
    }
}

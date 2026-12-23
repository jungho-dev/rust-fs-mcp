//! nearby.rs
//! core::config::nearby
//!
//! Hint for a path that does not exist: the deepest existing folder, its closest entry names, and
//! the same name found one folder level away.
//! The lookup runs on its own thread, so a stalled network drive costs the caller at most HINT_BUDGET.
//! One tools/call shares that budget across all its items, whether they run in turn or in parallel.
//!

use crate::core::cancel::current_cancel_flag;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::thread;
use std::time::{Duration, Instant};

// 호출자가 기다리는 상한 (테스트는 부하에 흔들리지 않게 넉넉히)
const HINT_BUDGET: Duration = Duration::from_millis(if cfg!(test) { 10_000 } else { 250 });
// 응답 없는 드라이브에 묶인 스레드 누적 상한
const MAX_LOOKUPS: usize = 32;
const MAX_ENTRIES: usize = 6;
const MAX_FOLDERS: usize = 128;
const MAX_HINT_BYTES: usize = 600;
// 비슷한 이름 하한 (천분율)
const MIN_SIMILARITY: usize = 400;

static ACTIVE_LOOKUPS: AtomicUsize = AtomicUsize::new(0);
static CALL_BUDGETS: Mutex<Vec<(Weak<AtomicBool>, CallBudget)>> = Mutex::new(Vec::new());

// 호출 하나의 남은 시간 (겹친 조회는 한 번만 차감)
struct CallBudget {
    left: Duration,
    running: usize,
    busy_since: Instant,
}
impl CallBudget {
    fn begin(&mut self, now: Instant) -> Duration {
        if self.running == 0 {
            self.busy_since = now;
        }
        self.running += 1;
        self.left
            .saturating_sub(now.saturating_duration_since(self.busy_since))
    }
    fn finish(&mut self, now: Instant) {
        self.running -= 1;
        if self.running == 0 {
            let spent = now.saturating_duration_since(self.busy_since);
            self.left = self.left.saturating_sub(spent);
        }
    }
}

// 조회 1건의 자리 (panic에도 반납)
struct LookupSlot;
impl Drop for LookupSlot {
    fn drop(&mut self) {
        ACTIVE_LOOKUPS.fetch_sub(1, Ordering::Relaxed);
    }
}

// 1. Hint text ----------------------------------------------------------------
// Appends to a "does not exist: <path>" message; empty when nothing was learned in time.
pub fn describe_nearby(path: &Path) -> String {
    // 요청 밖의 호출은 조회마다 전체 예산
    let Some(call) = current_cancel_flag() else {
        return describe_within(path, HINT_BUDGET);
    };

    // 1. 이 호출의 남은 시간
    let key = Arc::downgrade(&call);
    let mut budgets = CALL_BUDGETS.lock().unwrap_or_else(PoisonError::into_inner);
    budgets.retain(|(known, _)| known.strong_count() > 0);
    let at = match budgets.iter().position(|(known, _)| known.ptr_eq(&key)) {
        Some(at) => at,
        None => {
            let fresh = CallBudget {
                left: HINT_BUDGET,
                running: 0,
                busy_since: Instant::now(),
            };
            budgets.push((key.clone(), fresh));
            budgets.len() - 1
        }
    };
    let budget = budgets[at].1.begin(Instant::now());
    drop(budgets);

    // 2. 조회와 차감
    let hint = describe_within(path, budget);
    let mut budgets = CALL_BUDGETS.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some((_, spent)) = budgets.iter_mut().find(|(known, _)| known.ptr_eq(&key)) {
        spent.finish(Instant::now());
    }
    hint
}
fn describe_within(path: &Path, budget: Duration) -> String {
    if budget.is_zero() {
        return String::new();
    }
    let limit = Instant::now() + budget;
    let is_full = ACTIVE_LOOKUPS.fetch_add(1, Ordering::Relaxed) >= MAX_LOOKUPS;
    let slot = LookupSlot;
    if is_full {
        return String::new();
    }
    let (sender, receiver) = channel();
    let missing = path.to_path_buf();
    // 훑기는 상한 전에 끝내 마지막 결과까지 받는다
    let scan_limit = Instant::now() + budget * 3 / 5;
    let lookup = thread::Builder::new().spawn(move || {
        let _slot = slot;
        collect_hints(&missing, scan_limit, &sender);
    });
    if lookup.is_err() {
        return String::new();
    }
    let mut hint = String::new();
    while let Ok(part) = receiver.recv_timeout(limit.saturating_duration_since(Instant::now())) {
        hint.push_str(&part);
    }
    hint
}

// 2. Lookup -------------------------------------------------------------------
// Sends each finding as soon as it is known. A failed send only means the caller stopped waiting.
fn collect_hints(path: &Path, limit: Instant, sender: &Sender<String>) {
    // 1. 가장 깊은 기존 폴더
    if fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        let _ = sender.send("; it is a link whose target is missing".to_string());
        return;
    }
    let found = path
        .ancestors()
        .skip(1)
        .find_map(|parent| fs::metadata(parent).ok().map(|metadata| (parent, metadata)));
    let Some((base, metadata)) = found else {
        let _ = sender.send("; no parent folder exists either".to_string());
        return;
    };
    if !metadata.is_dir() {
        let _ = sender.send(format!("; {} is a file, not a folder", base.display()));
        return;
    }
    let Ok(rest) = path.strip_prefix(base) else {
        return;
    };
    let mut parts = rest.components();
    let Some(wanted) = parts.next() else {
        return;
    };
    let tail = parts.as_path();
    let _ = sender.send(format!("; nearest existing folder: {}", base.display()));

    // 2. 이름이 가까운 항목
    let wanted_grams = name_grams(&wanted.as_os_str().to_string_lossy());
    let mut closest: Vec<(usize, String)> = Vec::new();
    let mut folders: VecDeque<PathBuf> = VecDeque::new();
    let mut entry_count = 0usize;
    let mut is_cut = false;
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    // 읽기 오류는 되풀이되므로 첫 오류에서 멈춘다
    for entry in entries.map_while(Result::ok) {
        if entry_count.is_multiple_of(64) && Instant::now() >= limit {
            is_cut = true;
            break;
        }
        entry_count += 1;
        let is_dir = entry.file_type().is_ok_and(|kind| kind.is_dir());
        if is_dir && folders.len() < MAX_FOLDERS {
            folders.push_back(entry.path());
        }
        let mut name = entry.file_name().to_string_lossy().into_owned();
        let score = compare_grams(&wanted_grams, &name_grams(&name));
        if closest.len() == MAX_ENTRIES && closest.last().is_some_and(|last| last.0 >= score) {
            continue;
        }
        if is_dir {
            name.push('/');
        }
        let at = closest.partition_point(|known| known.0 >= score);
        closest.insert(at, (score, name));
        closest.truncate(MAX_ENTRIES);
    }
    let has_similar = closest.first().is_some_and(|best| best.0 >= MIN_SIMILARITY);
    if has_similar {
        closest.retain(|(score, _)| *score >= MIN_SIMILARITY);
    }
    let mut note = match (has_similar, entry_count) {
        (_, 0) if !is_cut => " (empty)".to_string(),
        (_, 0) => String::new(),
        (true, _) => "; closest entries: ".to_string(),
        (false, count) if count <= MAX_ENTRIES => "; entries: ".to_string(),
        (false, count) => format!("; no similar name among {count} entries"),
    };
    if note.ends_with(": ") {
        for (listed, (_, name)) in closest.iter().enumerate() {
            if listed > 0 && note.len() + name.len() > MAX_HINT_BYTES {
                break;
            }
            if listed > 0 {
                note.push_str(", ");
            }
            note.push_str(name);
        }
    }
    if is_cut && entry_count > 0 {
        note.push_str(&format!(" (first {entry_count} entries read)"));
    }
    let _ = sender.send(note);

    // 3. 한 단계 옆이나 아래에 있는 같은 이름 (흔한 이름은 단서가 못 되어 둘까지만)
    let siblings = base.parent().and_then(|parent| fs::read_dir(parent).ok());
    for entry in siblings.into_iter().flatten().map_while(Result::ok) {
        if folders.len() >= MAX_FOLDERS * 2 || Instant::now() >= limit {
            break;
        }
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) && entry.path() != base {
            folders.push_back(entry.path());
        }
    }
    let mut moved: Vec<PathBuf> = Vec::new();
    while let Some(folder) = folders.pop_front() {
        if Instant::now() >= limit {
            return;
        }
        let candidate = folder.join(wanted);
        if fs::metadata(&candidate).is_ok() {
            moved.push(candidate);
        }
    }
    if !tail.as_os_str().is_empty() {
        let whole: Vec<PathBuf> = moved
            .iter()
            .map(|candidate| candidate.join(tail))
            .filter(|candidate| fs::metadata(candidate).is_ok())
            .collect();
        if !whole.is_empty() {
            moved = whole;
        }
    }
    if (1..=2).contains(&moved.len()) {
        let shown: Vec<String> = moved
            .iter()
            .map(|candidate| candidate.display().to_string())
            .collect();
        let _ = sender.send(format!("; same name at: {}", shown.join(", ")));
    }
}

// 3. Name similarity ----------------------------------------------------------
// Sorted character pairs with edge marks; case and the separators '-', '_', ' ' compare equal.
fn name_grams(name: &str) -> Vec<(char, char)> {
    let mut grams = Vec::with_capacity(name.len() + 1);
    let mut before = '/';
    for ch in name.chars().flat_map(char::to_lowercase) {
        let ch = if matches!(ch, '_' | ' ') { '-' } else { ch };
        grams.push((before, ch));
        before = ch;
    }
    grams.push((before, '/'));
    grams.sort_unstable();
    grams
}
// Sorensen-Dice coefficient in thousandths.
fn compare_grams(left: &[(char, char)], right: &[(char, char)]) -> usize {
    let (mut left_at, mut right_at, mut shared) = (0usize, 0usize, 0usize);
    while let (Some(left_gram), Some(right_gram)) = (left.get(left_at), right.get(right_at)) {
        shared += usize::from(left_gram == right_gram);
        left_at += usize::from(left_gram <= right_gram);
        right_at += usize::from(right_gram <= left_gram);
    }
    shared * 2_000 / (left.len() + right.len())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::cancel::enter_cancel_scope;

    fn make_tree(name: &str, files: &[&str]) -> PathBuf {
        let root = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("rust-fs-mcp-nearby-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for file in files {
            let path = root.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, "x").unwrap();
        }
        root
    }
    #[test]
    fn names_the_deepest_folder_and_its_closest_entries() {
        let root = make_tree(
            "closest",
            &[
                "src/render_diff.rs",
                "src/render_table.rs",
                "src/main.rs",
                "src/a1.txt",
                "src/a2.txt",
                "src/a3.txt",
                "src/a4.txt",
            ],
        );
        let hint = describe_nearby(&root.join("src/render-dif.rs"));
        let folder = root.join("src");
        assert_eq!(
            hint,
            format!(
                "; nearest existing folder: {}; closest entries: render_diff.rs, render_table.rs",
                folder.display()
            )
        );
        let deep = describe_nearby(&root.join("sourcery/x/y.rs"));
        assert_eq!(
            deep,
            format!(
                "; nearest existing folder: {}; entries: src/",
                root.display()
            )
        );
        let unrelated = describe_nearby(&folder.join("zzzz"));
        assert!(
            unrelated.ends_with("; no similar name among 7 entries"),
            "{unrelated}"
        );
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn finds_a_folder_that_moved_one_level() {
        let root = make_tree(
            "moved",
            &[
                "asi/world/HorseBond/src/lib.rs",
                "asi/play/README.md",
                "asi/core/Dump/README.md",
                "asi/core/Fire/README.md",
            ],
        );
        for missing in ["asi/HorseBond/src/lib.rs", "asi/play/HorseBond/src/lib.rs"] {
            let missing: PathBuf = root.join(missing).components().collect();
            let hint = describe_nearby(&missing);
            let moved = root.join("asi/world/HorseBond/src/lib.rs");
            let moved: PathBuf = moved.components().collect();
            assert!(
                hint.ends_with(&format!("; same name at: {}", moved.display())),
                "{hint}"
            );
        }
        // 세 곳 이상에 있는 이름은 단서가 아니다
        let common = describe_nearby(&root.join("asi/core/README.md"));
        assert!(!common.contains("same name at"), "{common}");
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn explains_a_file_parent_an_empty_folder_and_a_missing_root() {
        let root = make_tree("shapes", &["note.txt"]);
        let below_file = describe_nearby(&root.join("note.txt/child"));
        assert_eq!(
            below_file,
            format!(
                "; {} is a file, not a folder",
                root.join("note.txt").display()
            )
        );
        fs::remove_file(root.join("note.txt")).unwrap();
        let in_empty = describe_nearby(&root.join("child"));
        assert!(in_empty.contains(" (empty)"), "{in_empty}");
        assert_eq!(
            describe_nearby(Path::new("no-such-root/child")),
            "; no parent folder exists either"
        );
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn one_call_spends_one_budget() {
        // 1. 겹친 조회는 합친 구간만 차감
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut budget = CallBudget {
            left: Duration::from_millis(250),
            running: 0,
            busy_since: start,
        };
        assert_eq!(budget.begin(at(0)), Duration::from_millis(250));
        assert_eq!(budget.begin(at(100)), Duration::from_millis(150));
        budget.finish(at(120));
        budget.finish(at(200));
        assert_eq!(budget.begin(at(9_000)), Duration::from_millis(50));
        budget.finish(at(9_060));
        assert_eq!(budget.begin(at(9_100)), Duration::ZERO);

        // 2. 다 쓴 호출만 단서 없음
        let root = make_tree("call-budget", &["note.txt"]);
        let missing = root.join("note.tx");
        let (spent, fresh) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let scope = enter_cancel_scope(Some(Arc::clone(&spent)));
        assert!(describe_nearby(&missing).contains("note.txt"));
        for (known, budget) in CALL_BUDGETS.lock().unwrap().iter_mut() {
            if known.ptr_eq(&Arc::downgrade(&spent)) {
                assert_eq!(budget.running, 0);
                budget.left = Duration::ZERO;
            }
        }
        assert_eq!(describe_nearby(&missing), "");
        drop(scope);
        let scope = enter_cancel_scope(Some(fresh));
        assert!(describe_nearby(&missing).contains("note.txt"));
        drop(scope);

        // 3. 끝난 호출의 기록 제거
        let key = Arc::downgrade(&spent);
        drop(spent);
        let scope = enter_cancel_scope(Some(Arc::new(AtomicBool::new(false))));
        assert!(!describe_nearby(&missing).is_empty());
        drop(scope);
        let known = CALL_BUDGETS.lock().unwrap();
        assert!(!known.iter().any(|(known, _)| known.ptr_eq(&key)));
        drop(known);
        fs::remove_dir_all(&root).unwrap();
    }
    #[test]
    fn expired_budget_and_long_names_stay_bounded() {
        let long_name = format!("{}.txt", "이름".repeat(40));
        let files: Vec<String> = (0..6).map(|index| format!("{index}{long_name}")).collect();
        let names: Vec<&str> = files.iter().map(String::as_str).collect();
        let root = make_tree("bounds", &names);
        let missing = root.join(&long_name);
        assert_eq!(describe_within(&missing, Duration::ZERO), "");
        let (sender, receiver) = channel();
        collect_hints(&missing, Instant::now(), &sender);
        drop(sender);
        let cut: String = receiver.iter().collect();
        assert_eq!(
            cut,
            format!("; nearest existing folder: {}", root.display())
        );
        let hint = describe_nearby(&missing);
        let listed = hint.split("closest entries: ").nth(1).unwrap();
        assert!(listed.len() <= MAX_HINT_BYTES, "{}", listed.len());
        assert!(listed.contains(&long_name));
        fs::remove_dir_all(&root).unwrap();
    }
}

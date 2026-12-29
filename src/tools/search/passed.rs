//! passed.rs
//! tools::search::passed
//!
//! The find-paths-by-attributes walk filter and its record of the entries a walk passed over.
//! Hidden and default-excluded entries are judged here, before they are listed, so an empty result
//! knows what was skipped and a second look can open only the recorded entries.
//!

use super::walk::ignore_walk_builder;
use ignore::{DirEntry, IncrementalIgnore};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

const PASSED_LIMIT: usize = 4096;

// 1. Record of passed entries -------------------------------------------------
pub(super) struct PassedEntry {
    pub(super) path: PathBuf,
    // 아니면 기본 제외나 .gitignore 대상
    pub(super) is_hidden: bool,
}
#[derive(Default)]
pub(super) struct PassLog {
    entries: Mutex<Vec<PassedEntry>>,
    // 상한을 넘겨 못 적은 항목
    overflowed: AtomicBool,
    saw_repo: AtomicBool,
}
impl PassLog {
    fn add(&self, path: &Path, is_hidden: bool) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= PASSED_LIMIT {
            self.overflowed.store(true, Ordering::Relaxed);
            return;
        }
        entries.push(PassedEntry {
            path: path.to_path_buf(),
            is_hidden,
        });
    }
    pub(super) fn take_entries(&self) -> Vec<PassedEntry> {
        std::mem::take(&mut *self.entries.lock().unwrap_or_else(PoisonError::into_inner))
    }
    pub(super) fn has_entries(&self) -> bool {
        !self
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }
    pub(super) fn has_overflowed(&self) -> bool {
        self.overflowed.load(Ordering::Relaxed)
    }
    pub(super) fn has_repo(&self) -> bool {
        self.saw_repo.load(Ordering::Relaxed)
    }
}

// 2. Walk filter --------------------------------------------------------------
#[derive(Clone, Copy)]
pub(super) struct FilterRules {
    pub(super) include_hidden: bool,
    pub(super) default_excludes: bool,
    pub(super) respect_ignore: bool,
    pub(super) records_passed: bool,
    // .gitignore 대상을 찾는 순회
    pub(super) finds_ignored: bool,
}
pub(super) struct WalkFilter {
    root: PathBuf,
    rules: FilterRules,
    // 필요할 때만 만드는 규칙 판정기
    matcher: OnceLock<Option<Mutex<IncrementalIgnore>>>,
    // 폴더별 숨은 이름 예외 유무
    exceptions: Mutex<HashMap<PathBuf, bool>>,
    // 경로 바이트별 하위 허용 여부
    opened: Option<HashMap<Vec<u8>, bool>>,
    log: Arc<PassLog>,
}
impl WalkFilter {
    // With `opened`, the walk reaches only those entries and what lies below them.
    pub(super) fn new(
        root: &Path,
        rules: FilterRules,
        opened: Option<&[PassedEntry]>,
        log: Arc<PassLog>,
    ) -> Self {
        Self {
            root: root.to_path_buf(),
            rules,
            matcher: OnceLock::new(),
            exceptions: Mutex::default(),
            opened: opened.map(|entries| map_opened(root, entries)),
            log,
        }
    }
    pub(super) fn admits(&self, entry: &DirEntry) -> bool {
        // 1. 다시 볼 항목
        let path = entry.path();
        if let Some(opened) = &self.opened
            && !is_opened(&self.root, opened, path)
        {
            return false;
        }

        // 2. 기본 제외
        let name = entry.file_name();
        if name == ".git" {
            self.log.saw_repo.store(true, Ordering::Relaxed);
        }
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        let excluded = self.rules.default_excludes
            && is_dir
            && (name == "node_modules" || name == "target" || name == ".git");
        if excluded && !self.rules.finds_ignored {
            if self.rules.records_passed {
                self.log.add(path, false);
            }
            return false;
        }

        // 3. hidden 과 .gitignore 예외 규칙
        let hidden = !self.rules.include_hidden && is_hidden(entry);
        if !hidden && !self.rules.finds_ignored {
            return true;
        }
        let asks_rules =
            self.rules.respect_ignore && (self.rules.finds_ignored || self.has_exception(path));
        let matcher = if asks_rules {
            self.matcher
                .get_or_init(|| {
                    ignore_walk_builder(&self.root, true, true)
                        .build_matchers()
                        .pop()
                        .map(Mutex::new)
                })
                .as_ref()
        } else {
            None
        };
        let verdict = matcher.map(|matcher| {
            matcher
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .matched(path.strip_prefix(&self.root).unwrap_or(path), is_dir)
        });
        if self.rules.finds_ignored && verdict.as_ref().is_some_and(|verdict| verdict.is_ignore()) {
            self.log.add(path, false);
            return false;
        }
        if !hidden || verdict.is_some_and(|verdict| verdict.is_whitelist()) {
            return !excluded;
        }
        if self.rules.records_passed {
            self.log.add(path, true);
        }
        false
    }
    // 상위 .gitignore 의 숨은 이름 예외('!') 유무
    // - 규칙 재컴파일 없는 사전 판정
    fn has_exception(&self, path: &Path) -> bool {
        let Some(folder) = path.parent() else {
            return false;
        };
        let mut known = self
            .exceptions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(found) = known.get(folder) {
            return *found;
        }

        // 1. 루트 위쪽은 실제 경로 기준
        let mut folders: Vec<PathBuf> = folder
            .ancestors()
            .take_while(|above| above.starts_with(&self.root))
            .map(Path::to_path_buf)
            .collect();
        if !self.root.join(".git").exists()
            && let Ok(real) = std::fs::canonicalize(&self.root)
        {
            folders.extend(real.ancestors().skip(1).map(Path::to_path_buf));
        }

        // 2. 저장소 경계까지 규칙 줄 확인
        let mut found = false;
        for above in &folders {
            let rules = std::fs::read(above.join(".gitignore")).unwrap_or_default();
            found |= rules.split(|byte| *byte == b'\n').any(|line| {
                line.strip_prefix(b"!").is_some_and(|rule| {
                    rule.split(|byte| *byte == b'/')
                        .any(|part| matches!(part.first(), Some(b'.' | b'*' | b'?' | b'[' | b'\\')))
                })
            });
            if found || above.join(".git").exists() {
                break;
            }
        }
        known.insert(folder.to_path_buf(), found);
        found
    }
}
// 항목별 하위 허용 여부 (상위 폴더는 통과만)
fn map_opened(root: &Path, entries: &[PassedEntry]) -> HashMap<Vec<u8>, bool> {
    let mut opened: HashMap<Vec<u8>, bool> = HashMap::new();
    for entry in entries {
        opened.insert(entry.path.as_os_str().as_encoded_bytes().to_vec(), true);
        for above in entry.path.ancestors().skip(1) {
            if above == root {
                break;
            }
            opened
                .entry(above.as_os_str().as_encoded_bytes().to_vec())
                .or_default();
        }
    }
    opened
}
// 루트 바로 아래 이름부터 내려가며 판정
fn is_opened(root: &Path, opened: &HashMap<Vec<u8>, bool>, path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    let first = root.as_os_str().len() + 1;
    for end in first..=bytes.len() {
        let is_name_end = bytes
            .get(end)
            .is_none_or(|byte| std::path::is_separator(char::from(*byte)));
        if !is_name_end {
            continue;
        }
        match opened.get(&bytes[..end]) {
            Some(true) => return true,
            Some(false) => {}
            None => return false,
        }
    }
    true
}
fn is_hidden(entry: &DirEntry) -> bool {
    if entry.file_name().as_encoded_bytes().first() == Some(&b'.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        entry
            .metadata()
            .is_ok_and(|meta| meta.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0)
    }
    #[cfg(not(windows))]
    false
}

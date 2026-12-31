//! write.rs
//! tools::fs::write
//!
//! write-file handler plus the staged commit step shared with the edit tools.
//! A commit swaps one complete file into the name; staged files of killed servers are swept later.
//!

use super::shared::{
    FileStamp, LOCK_WAIT, NOT_TEXT, Swap, Target, adapt_eol, detect_dominant_eol,
    ensure_parent_dir, has_name, hash_name, lf_to_crlf, lock_targets, open_regular_file,
    replace_name, swap_for, write_touched,
};
use crate::core::batch::{create_batch_response, run_batch_mutation};
use crate::core::config::target_path;
use crate::core::encoding::{DecodedText, decode_bytes, encode_text, looks_utf16_prefix};
use crate::core::response::RawResult;
use crate::tools::args::common::item_content;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read, Seek, Write};
#[cfg(windows)]
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, UNIX_EPOCH};

// 추가 쓰기의 인코딩·줄 끝 판정 표본
const APPEND_SAMPLE_BYTES: u64 = 64 * 1024;
// 교체 전후 비교 상한 (넘으면 줄 끝 맞춤과 인코딩·줄 끝 안내 생략)
const COMPARE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const BINARY_PROBE_BYTES: usize = 8 * 1024;
// 임시 파일 이름에 남기는 원본 글자 수 (이름 길이 한도 안)
const STAGED_NAME_CHARS: usize = 32;
const STAGED_SUFFIX: &str = ".fsmcp.tmp";
// 핸들 권한
#[cfg(windows)]
const GENERIC_READ: u32 = 0x8000_0000;
#[cfg(windows)]
const GENERIC_WRITE: u32 = 0x4000_0000;
#[cfg(windows)]
const WRITE_DAC: u32 = 0x0004_0000;
#[cfg(windows)]
const WRITE_OWNER: u32 = 0x0008_0000;
#[cfg(windows)]
const FILE_SHARE_DELETE: u32 = 4;
// 정리가 건드리지 않는 임시 파일 (원본이 중간에 끊긴 쓰기일 수 있음)
const KEPT_SUFFIX: &str = ".kept.fsmcp.tmp";
// 남은 임시 파일의 판정 나이 겸 폴더별 정리 간격
const LEFTOVER_AGE: Duration = Duration::from_secs(600);
// 폴더별 마지막 정리 시각
static SWEPT_FOLDERS: Mutex<BTreeMap<PathBuf, Instant>> = Mutex::new(BTreeMap::new());

// 1. File write tool ----------------------------------------------------------
pub fn handle_write_file(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    // 독립 경로만 건드리는 mutation 배치는 병렬(충돌·조상 관계는 순차 폴백).
    let results = run_batch_mutation(items, write_touched, write_item);
    create_batch_response("write-file", results, false)
}
fn write_item(item: &Value) -> RawResult {
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };

    let content = match item_content(item, "content", "content_path") {
        Ok(content) => content,
        Err(error) => return RawResult::error(error),
    };
    let target = match target_path(path) {
        Ok(path) => Target::resolve(path),
        Err(error) => return RawResult::error(error),
    };
    let _guard = match lock_targets(&[&target], LOCK_WAIT) {
        Ok(guard) => guard,
        Err(error) => return RawResult::error(error),
    };
    let path = target.path.as_path();
    let mode = item
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("rewrite");
    let (content, converted) = if mode == "append" {
        (content, None)
    } else {
        fit_original(&target.real, content)
    };
    let write_content = || {
        if mode == "append" {
            append_text(&target.real, &content)
        } else {
            commit_file(&target.real, content.as_bytes(), None).map(|()| content.len())
        }
    };
    // 선쓰기 후 실패 시 부모 생성 (mkdir 선행 생략)
    let mut result = write_content();
    if result
        .as_ref()
        .is_err_and(|error| error.kind() == ErrorKind::NotFound)
    {
        if let Err(error) = ensure_parent_dir(path) {
            return RawResult::error(error);
        }
        result = write_content();
    }

    match result {
        Ok(bytes) => {
            let mut text = format!("Wrote {bytes} bytes to {}", path.display());
            let mut structured = json!({
                "path": path.display().to_string(),
                "bytes": bytes,
                "mode": mode
            });
            if let Some(converted) = converted {
                text.push_str(&format!(" ({converted})"));
                structured["converted"] = json!(converted);
            }
            RawResult::structured(text, structured)
        }
        Err(_) if target.real.is_dir() => {
            RawResult::error(format!("Path is a directory: {}", path.display()))
        }
        Err(error) => RawResult::error(format!("Failed to write {}: {error}", path.display())),
    }
}
// LF 로 온 새 내용을 원본의 CRLF 에 맞추고, 그래도 바뀌는 인코딩과 줄 끝을 돌려준다
// - `\r\n` 이 든 내용은 보낸 그대로, 셔뱅 스크립트는 LF 그대로 (CR 이 붙은 셔뱅은 실행되지 않음)
fn fit_original(path: &Path, content: String) -> (String, Option<String>) {
    let Some(before) = read_original(path) else {
        return (content, None);
    };
    let is_crlf = detect_dominant_eol(before.text.as_bytes()) == "\r\n";
    let keeps_lf = content.contains("\r\n") || content.starts_with("#!");
    let content = if is_crlf && !keeps_lf {
        lf_to_crlf(&content)
    } else {
        content
    };
    let converted = describe_conversion(&before, &content);
    (content, converted)
}
// 비교할 수 있는 원본 (새 파일, 빈 파일, 큰 파일, 바이너리는 None)
fn read_original(path: &Path) -> Option<DecodedText> {
    let (mut file, metadata) = open_regular_file(path).ok()?;
    let is_comparable = metadata.is_file() && (1..=COMPARE_MAX_BYTES).contains(&metadata.len());
    if !is_comparable {
        return None;
    }
    let mut before = Vec::with_capacity(metadata.len() as usize);
    file.read_to_end(&mut before).ok()?;
    let has_nul = before[..before.len().min(BINARY_PROBE_BYTES)].contains(&0);
    if has_nul && !looks_utf16_prefix(&before) {
        return None;
    }
    Some(decode_bytes(before))
}
// 교체로 바뀌는 인코딩과 줄 끝 (빈 내용은 None)
fn describe_conversion(before: &DecodedText, content: &str) -> Option<String> {
    if content.is_empty() {
        return None;
    }

    // 1. 인코딩
    let [old_utf8, new_utf8] = [before.text.as_str(), content].map(|text| {
        if text.starts_with('\u{FEFF}') {
            "UTF-8 BOM"
        } else {
            "UTF-8"
        }
    });
    let old_encoding = if before.lossy {
        "unknown encoding"
    } else {
        before.legacy_label().unwrap_or(old_utf8)
    };
    let mut changes = Vec::new();
    if old_encoding != new_utf8 {
        changes.push(format!("{old_encoding} -> {new_utf8}"));
    }

    // 2. 줄 끝 (양쪽에 줄바꿈이 있을 때)
    let has_lines = before.text.contains('\n') && content.contains('\n');
    let [old_eol, new_eol] = [before.text.as_str(), content].map(|text| {
        if detect_dominant_eol(text.as_bytes()) == "\r\n" {
            "CRLF"
        } else {
            "LF"
        }
    });
    if has_lines && old_eol != new_eol {
        changes.push(format!("{old_eol} -> {new_eol}"));
    }
    (!changes.is_empty()).then(|| changes.join(", "))
}
// 기존 파일의 인코딩과 줄 끝으로 덧붙이고, 덧붙인 바이트 수를 돌려준다
fn append_text(path: &Path, content: &str) -> io::Result<usize> {
    let mut file = OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)?;
    if let Some(folder) = path.parent() {
        start_sweep(folder, Instant::now());
    }

    // 1. 앞부분 표본 (ASCII 만 덧붙이면 UTF-16 여부만 필요)
    let mut existing = Vec::new();
    (&mut file)
        .take(APPEND_SAMPLE_BYTES)
        .read_to_end(&mut existing)?;
    if existing.is_empty() {
        file.write_all(content.as_bytes())?;
        return Ok(content.len());
    }
    let content = content.strip_prefix('\u{FEFF}').unwrap_or(content);
    if content.is_ascii() && !looks_utf16_prefix(&existing) {
        let (content, _) = adapt_eol(&existing, content.to_string());
        file.write_all(content.as_bytes())?;
        return Ok(content.len());
    }

    // 2. 전체 판독으로 인코딩 확정
    file.read_to_end(&mut existing)?;
    let decoded = decode_bytes(existing);
    if decoded.lossy {
        return Err(io::Error::other(format!("the file {NOT_TEXT}")));
    }
    let (content, _) = adapt_eol(decoded.text.as_bytes(), content.to_string());
    let bytes = encode_text(&content, decoded.encoding, false).map_err(io::Error::other)?;
    file.write_all(&bytes)?;
    Ok(bytes.len())
}
// 2. Staged commit ------------------------------------------------------------
// 같은 폴더의 임시 파일. 교체에 쓰이지 않으면 Drop 에서 지운다.
struct Staged {
    path: PathBuf,
    keep: bool,
}
impl Staged {
    // 제자리 쓰기 직전: 서버가 죽어도 정리되지 않는 이름으로 바꾼다. 삭제 권한이 없는 폴더는 바꾸지도 정리하지도 못하므로 그대로 둔다.
    fn protect(&mut self) {
        let name = self.path.file_name().unwrap_or_default().to_string_lossy();
        let name = name.strip_suffix(STAGED_SUFFIX).unwrap_or(&name);
        let kept = self.path.with_file_name(format!("{name}{KEPT_SUFFIX}"));
        if fs::rename(&self.path, &kept).is_ok() {
            self.path = kept;
        }
    }
}
impl Drop for Staged {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
        }
    }
}
// 새 내용을 임시 파일에 다 쓴 뒤 원본 자리에 놓는다 (이름 변경이 안 되는 대체 스트림은 제자리 쓰기). expected 가 있으면 판독 뒤 바뀐 파일은 건드리지 않는다.
// 어느 단계에서 끊겨도 옛 내용이나 새 내용 하나는 온전히 남는다. path 는 심링크를 푼 실제 경로다.
pub(super) fn commit_file(
    path: &Path,
    bytes: &[u8],
    expected: Option<&FileStamp>,
) -> io::Result<()> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let is_stream = cfg!(windows) && name.contains(':');

    // 1. 임시 파일 (폴더에 만들 수 없으면 제자리 쓰기만 가능)
    let (mut staged, staged_file) = match stage(path, bytes) {
        Ok((staged, file)) => (Some(staged), Some(file)),
        Err(error) if error.kind() == ErrorKind::PermissionDenied => (None, None),
        Err(error) => return Err(error),
    };
    if let (Some(_), Some(folder)) = (&staged, path.parent()) {
        start_sweep(folder, Instant::now());
    }

    // 2. 원본 고정: 다른 프로그램의 쓰기를 막은 채 판독 시점과 비교
    let current = match open_exclusive(path, false) {
        Ok(file) => file.metadata().map(|metadata| Some((file, metadata)))?,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if expected.is_some() {
                return Err(changed_error());
            }
            // 끊긴 링크는 링크를 따라 직접 생성
            if fs::symlink_metadata(path).is_ok() {
                return fs::write(path, bytes);
            }
            let Some(staged) = staged.as_mut().filter(|_| !is_stream) else {
                staged.iter_mut().for_each(Staged::protect);
                return create_file(path, bytes);
            };
            let placed = fs::rename(&staged.path, path);
            // 삭제 권한이 없는 폴더는 이름을 못 바꾼다
            if placed
                .as_ref()
                .is_err_and(|error| error.kind() == ErrorKind::PermissionDenied)
            {
                staged.protect();
                return create_file(path, bytes);
            }
            staged.keep = placed.is_ok();
            return placed;
        }
        Err(_) => None,
    };
    if let Some((_, metadata)) = &current {
        // 장치·파이프
        if !metadata.is_file() {
            return fs::write(path, bytes);
        }
        if expected.is_some_and(|expected| *expected != FileStamp::of(metadata)) {
            return Err(changed_error());
        }
        #[cfg(unix)]
        if let Some(staged_file) = &staged_file {
            staged_file.set_permissions(metadata.permissions())?;
        }
    }

    // 3. 교체할 파일 (원본만의 정보를 옮기지 못하면 같은 파일에 쓴다)
    let swap = match (&current, &staged_file) {
        (Some((file, metadata)), Some(staged)) if !is_stream => {
            swap_for(path, (file, metadata), staged, false)
        }
        _ => Swap::InPlace,
    };
    drop(staged_file);
    #[cfg(windows)]
    let (swap, mut copy) = match (swap, &current) {
        (Swap::Copy, Some((file, metadata))) => {
            let copy = stage_copy(path, (file, metadata), bytes).ok().flatten();
            let swap = copy.as_ref().map_or(Swap::InPlace, |_| Swap::Rename);
            (swap, copy)
        }
        _ => (swap, None),
    };
    #[cfg(not(windows))]
    let mut copy: Option<Staged> = None;

    // 4. 이름 하나를 한 번에 바꾼다
    if swap == Swap::Rename
        && let Some((file, _)) = &current
        && let Some(source) = copy.as_mut().or(staged.as_mut())
        && replace_name(&source.path, &name_on_disk(path, file)).is_ok()
    {
        source.keep = true;
        return Ok(());
    }
    drop(copy);
    drop(current);
    overwrite(path, bytes, expected, staged.as_mut())
}
// 원본의 사본에 새 내용을 쓴다 (속성, 대체 스트림, 암호화가 따라온다). 옮기지 못한 것이 있으면 None.
#[cfg(windows)]
fn stage_copy(
    path: &Path,
    current: (&File, &fs::Metadata),
    bytes: &[u8],
) -> io::Result<Option<Staged>> {
    // 1. 사본
    let (copy, empty) = stage(path, &[])?;
    drop(empty);
    fs::copy(path, &copy.path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true);
    let opened = [WRITE_DAC | WRITE_OWNER, WRITE_DAC, 0]
        .into_iter()
        .find_map(|rights| {
            options.access_mode(GENERIC_READ | GENERIC_WRITE | rights);
            options.open(&copy.path).ok()
        });
    let Some(mut file) = opened else {
        return Ok(None);
    };

    // 2. 새 내용 (압축, 희소 표시는 빈 파일에)
    file.set_len(0)?;
    let swap = swap_for(path, current, &file, true);
    if swap != Swap::Rename {
        return Ok(None);
    }
    file.write_all(bytes)?;
    Ok(Some(copy))
}
// 요청 표기와 다른 디스크의 이름 (대소문자, 8.3 짧은 이름)
fn name_on_disk(path: &Path, current: &File) -> PathBuf {
    if path.file_name().is_some_and(|name| has_name(current, name)) {
        return path.to_path_buf();
    }
    let resolved = fs::canonicalize(path).ok();
    let folder = path
        .parent()
        .and_then(|parent| fs::canonicalize(parent).ok());
    // 다른 폴더의 경로는 지워지는 중인 파일
    resolved
        .filter(|resolved| resolved.parent() == folder.as_deref())
        .and_then(|resolved| Some(path.with_file_name(resolved.file_name()?)))
        .unwrap_or_else(|| path.to_path_buf())
}
// 임시 파일을 거칠 수 없는 새 파일. 다 쓰지 못하면 지운다.
fn create_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let Err(error) = file.write_all(bytes) else {
        return Ok(());
    };
    drop(file);
    let Err(left) = fs::remove_file(path) else {
        return Err(error);
    };
    Err(io::Error::other(format!(
        "{error}; an incomplete file is left ({left})"
    )))
}
// 같은 파일에 덮어쓰기. 끝날 때까지 임시 파일을 남겨 중단돼도 새 내용이 있다.
fn overwrite(
    path: &Path,
    bytes: &[u8],
    expected: Option<&FileStamp>,
    mut staged: Option<&mut Staged>,
) -> io::Result<()> {
    let mut file = open_exclusive(path, true)?;
    if expected.is_some_and(|expected| {
        file.metadata()
            .is_ok_and(|metadata| *expected != FileStamp::of(&metadata))
    }) {
        return Err(changed_error());
    }
    if let Some(staged) = staged.as_mut() {
        staged.protect();
    }
    let written = file
        .rewind()
        .and_then(|()| file.write_all(bytes))
        .and_then(|()| file.set_len(bytes.len() as u64));
    let Err(error) = written else {
        return Ok(());
    };
    let Some(staged) = staged else {
        return Err(error);
    };
    staged.keep = true;
    Err(kept_error(&error, &staged.path))
}
fn changed_error() -> io::Error {
    io::Error::other("the file changed on disk after it was read; nothing was written, retry")
}
fn kept_error(error: &io::Error, staged: &Path) -> io::Error {
    io::Error::other(format!(
        "{error}; the complete new content is kept in {}",
        staged.display()
    ))
}
fn stage(path: &Path, bytes: &[u8]) -> io::Result<(Staged, File)> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::from(ErrorKind::PermissionDenied))?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let stream = name.split_once(':').filter(|_| cfg!(windows));
    let name = stream.map_or(&*name, |(name, _)| name);
    let hash = hash_file_name(name);
    let base: String = name.chars().take(STAGED_NAME_CHARS).collect();
    let stamp = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    // 원본의 소유자와 ACL 을 이 핸들로 옮긴다
    #[cfg(windows)]
    options.access_mode(GENERIC_READ | GENERIC_WRITE | WRITE_DAC | WRITE_OWNER);
    for attempt in 0u32..16 {
        let name = format!(".{base}.{hash:016x}-{stamp}-{attempt}{STAGED_SUFFIX}");
        let candidate = parent.join(name);
        match options.open(&candidate) {
            Ok(mut file) => {
                let staged = Staged {
                    path: candidate,
                    keep: false,
                };
                // 정리하는 서버에 사용 중임을 알린다 (Windows 는 열린 핸들로 충분)
                #[cfg(unix)]
                let _ = file.try_lock();
                // 쓰기 실패 시 핸들을 먼저 닫아야 지워진다
                if let Err(error) = file.write_all(bytes) {
                    drop(file);
                    return Err(error);
                }
                return Ok((staged, file));
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) if error.kind() == ErrorKind::NotFound => return Err(error),
            // 보안 권한을 주지 않는 공유 폴더
            #[cfg(windows)]
            Err(_) if attempt == 0 => {
                options.access_mode(GENERIC_READ | GENERIC_WRITE);
            }
            // 폴더가 쓰기를 막으면 제자리 쓰기로
            Err(_) => break,
        }
    }
    Err(ErrorKind::PermissionDenied.into())
}
// Windows 는 쓰기 공유를 거부해 다른 프로그램이 끼어들지 못하게 연다. 이미 쓰기로 열려 있으면 공유로 물러난다.
fn open_exclusive(path: &Path, write: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(windows)]
    {
        // 다른 프로세스가 파일을 연 동안의 재시도
        const OPEN_RETRIES: u32 = 5;
        const OPEN_RETRY_PAUSE: Duration = Duration::from_millis(10);
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_DELETE);
        for _ in 0..OPEN_RETRIES {
            match options.open(path) {
                Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => {
                    std::thread::sleep(OPEN_RETRY_PAUSE);
                }
                opened => return opened,
            }
        }
        options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE);
    }
    options.open(path)
}
// 3. Leftover sweep -----------------------------------------------------------
// 강제 종료된 서버가 남긴 임시 파일을 폴더마다 간격에 한 번, 쓰기를 늦추지 않게 따로 지운다
fn start_sweep(folder: &Path, now: Instant) -> Option<JoinHandle<()>> {
    let mut swept = SWEPT_FOLDERS.lock().unwrap_or_else(PoisonError::into_inner);
    let is_recent = |last: &Instant| now.saturating_duration_since(*last) < LEFTOVER_AGE;
    if swept.get(folder).is_some_and(is_recent) {
        return None;
    }
    swept.retain(|_, last| is_recent(last));
    swept.insert(folder.to_path_buf(), now);
    drop(swept);

    let folder = folder.to_path_buf();
    let sweeper = thread::Builder::new().name("fs-mcp-sweep".to_string());
    // 스레드를 못 만들면 다음 간격에
    sweeper.spawn(move || sweep_leftovers(&folder)).ok()
}
fn sweep_leftovers(folder: &Path) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    let mut hashes = None;
    for entry in entries.flatten() {
        // 1. 이 서버의 이름 꼴과 나이
        let name = entry.file_name();
        let Some((base, hash)) = name.to_str().and_then(parse_staged_name) else {
            continue;
        };
        let modified = entry.metadata().ok().filter(fs::Metadata::is_file);
        let modified = modified.and_then(|metadata| metadata.modified().ok());
        let age = modified.and_then(|modified| modified.elapsed().ok());
        if age.is_none_or(|age| age <= LEFTOVER_AGE) {
            continue;
        }

        // 2. 원본이 없으면 유일한 사본일 수 있다 (잘린 이름은 폴더의 이름 해시로 찾는다)
        let is_named = hash_file_name(base) == hash && folder.join(base).is_file();
        let has_original = is_named
            || hashes
                .get_or_insert_with(|| hash_folder(folder))
                .contains(&hash);
        if !has_original {
            continue;
        }

        // 3. 다른 프로세스가 연 파일은 남긴다
        let path = entry.path();
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(windows)]
        options.share_mode(FILE_SHARE_DELETE);
        let Ok(held) = options.open(&path) else {
            continue;
        };
        if held.try_lock().is_ok() {
            let _ = fs::remove_file(&path);
        }
    }
}
// `.<이름 앞부분>.<이름 해시>-<시각>-<번호>.fsmcp.tmp` 의 이름 앞부분과 해시
fn parse_staged_name(name: &str) -> Option<(&str, u64)> {
    let name = name.strip_prefix('.')?.strip_suffix(STAGED_SUFFIX)?;
    let (base, mark) = name.rsplit_once('.')?;
    let mut parts = mark.split('-');
    let (hash, stamp, attempt) = (parts.next()?, parts.next()?, parts.next()?);
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    let is_ours =
        parts.next().is_none() && hash.len() == 16 && is_number(stamp) && is_number(attempt);
    let hash = u64::from_str_radix(hash, 16).ok()?;
    is_ours.then_some((base, hash))
}
fn hash_folder(folder: &Path) -> HashSet<u64> {
    let entries = fs::read_dir(folder).into_iter().flatten().flatten();
    entries
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| hash_file_name(&entry.file_name().to_string_lossy()))
        .collect()
}
// Windows 는 대소문자를 가리지 않는다
fn hash_file_name(name: &str) -> u64 {
    if cfg!(windows) {
        hash_name(&name.to_lowercase())
    } else {
        hash_name(name)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::{
        handle_edit_lines_by_number, handle_read_whole_files, handle_replace_pattern_in_files,
        handle_replace_text_block, make_temp_dir,
    };
    use std::time::SystemTime;

    #[test]
    fn atomic_write_leaves_no_temp_files() {
        let dir = make_temp_dir("rust-fs-mcp-atomic-write");
        let path = dir.join("sample.txt");
        std::fs::write(&path, "old").unwrap();
        let result = handle_write_file(&json!({
            "items": [{ "path": path.display().to_string(), "content": "new content" }]
        }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new content");
        let leftovers: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn atomic_write_through_symlink_keeps_the_link() {
        let dir = make_temp_dir("rust-fs-mcp-symlink-write");
        let target = dir.join("real.txt");
        let link = dir.join("link.txt");
        std::fs::write(&target, "old").unwrap();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link);
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link);
        // 심링크 생성 불가 환경 건너뜀
        if linked.is_err() {
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let result = handle_write_file(&json!({
            "items": [{ "path": link.display().to_string(), "content": "new" }]
        }));
        assert!(!result.is_error, "{result:?}");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn writes_and_reads_file() {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!(
                "rust-fs-mcp-test-{}",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));

        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.txt");
        let write = handle_write_file(&json!({
            "items": [{ "path": path.display().to_string(), "content": "abc" }]
        }));
        assert!(!write.is_error, "{write:?}");

        let read = handle_read_whole_files(&json!({ "paths": [path.display().to_string()] }));
        assert!(!read.is_error);
        fs::remove_dir_all(&dir).unwrap();
    }
    fn write_items(items: Value) -> RawResult {
        handle_write_file(&json!({ "items": items }))
    }
    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "tmp"))
            .collect()
    }
    #[test]
    fn append_follows_the_file_encoding_and_line_ends() {
        let dir = make_temp_dir("rust-fs-mcp-append-encoding");
        let path = dir.join("a.txt");
        let wide = |text: &str| -> Vec<u8> {
            let units = text.encode_utf16().flat_map(u16::to_le_bytes);
            [0xFF, 0xFE].into_iter().chain(units).collect()
        };
        let euc = |text: &str| encoding_rs::EUC_KR.encode(text).0.into_owned();
        for (before, content, after) in [
            (euc("한글\n"), "추가\n", euc("한글\n추가\n")),
            (wide("가\r\n"), "나\n", wide("가\r\n나\r\n")),
            (wide("가\r\n"), "x\n", wide("가\r\nx\r\n")),
            (b"a\r\n".to_vec(), "b\nc\n", b"a\r\nb\r\nc\r\n".to_vec()),
            (
                "\u{FEFF}a\n".into(),
                "\u{FEFF}한\n",
                "\u{FEFF}a\n한\n".into(),
            ),
            (Vec::new(), "\u{FEFF}한\n", "\u{FEFF}한\n".into()),
        ] {
            std::fs::write(&path, &before).unwrap();
            let result = write_items(json!([
                { "path": path.display().to_string(), "content": content, "mode": "append" }
            ]));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read(&path).unwrap(), after, "{content:?}");
        }
        // 표현할 수 없는 글자는 파일을 건드리지 않는다
        std::fs::write(&path, euc("한글\n")).unwrap();
        let refused = write_items(json!([
            { "path": path.display().to_string(), "content": "🙂", "mode": "append" }
        ]));
        assert!(refused.is_error, "{refused:?}");
        assert_eq!(std::fs::read(&path).unwrap(), euc("한글\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn append_creates_missing_folders() {
        let dir = make_temp_dir("rust-fs-mcp-append-new");
        let path = dir.join("new").join("deep").join("a.txt");
        for mode in ["append", "append", "rewrite"] {
            let result = write_items(json!([
                { "path": path.display().to_string(), "content": "x\n", "mode": mode }
            ]));
            assert!(!result.is_error, "{result:?}");
        }
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "x\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
    #[test]
    fn names_up_to_the_file_system_limit_are_written_and_edited() {
        let dir = make_temp_dir("rust-fs-mcp-long-names");
        let mut names: Vec<String> = [217, 221, 229, 251]
            .map(|length| format!("{}.txt", "n".repeat(length)))
            .to_vec();
        // NTFS 한도는 글자 수, 그 밖은 바이트 수
        names.push("가".repeat(if cfg!(windows) { 255 } else { 85 }));
        for name in names {
            let path = dir.join(&name).display().to_string();
            for content in ["one\n", "one\ntwo\n"] {
                let result = write_items(json!([{ "path": path, "content": content }]));
                assert!(!result.is_error, "{result:?}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
            }
            for result in [
                handle_replace_text_block(&json!({ "items": [
                    { "file_path": path, "old_string": "one", "new_string": "1" }
                ] })),
                handle_edit_lines_by_number(&json!({ "items": [
                    { "file_path": path, "start_line": 2, "end_line": 2, "replacement": "2" }
                ] })),
                handle_replace_pattern_in_files(&json!({ "items": [
                    { "file_path": path, "pattern": "(\\d)\\n", "replacement": "$1;" }
                ] })),
            ] {
                assert!(!result.is_error, "{result:?}");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "1;2;");
            assert_eq!(names_in(&dir), [name]);
            std::fs::remove_file(&path).unwrap();
        }

        // 한도를 넘는 이름은 흔적 없이 거부
        let over = dir.join("n".repeat(256)).display().to_string();
        let refused = write_items(json!([{ "path": over, "content": "x" }]));
        assert!(refused.is_error, "{refused:?}");
        assert!(names_in(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn replaced_encoding_and_line_ends_are_named() {
        let dir = make_temp_dir("rust-fs-mcp-write-converted");
        let path = dir.join("a.txt");
        let euc = |text: &str| encoding_rs::EUC_KR.encode(text).0.into_owned();
        let wide: Vec<u8> = "\u{FEFF}가\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        for (before, content, converted) in [
            (
                euc("한글\r\n"),
                "#!/bin/sh\n",
                "EUC-KR -> UTF-8, CRLF -> LF",
            ),
            (euc("한글\r\n"), "새글\r\n", "EUC-KR -> UTF-8"),
            (wide, "나\r\n", "UTF-16LE -> UTF-8"),
            (b"caf\xE9\n".to_vec(), "cafe\n", "unknown encoding -> UTF-8"),
            ("\u{FEFF}a\n".into(), "a\n", "UTF-8 BOM -> UTF-8"),
            (b"a\n".to_vec(), "a\r\n", "LF -> CRLF"),
            // 알릴 것이 없는 교체
            ("한글\r\n".into(), "새글\r\n", ""),
            (b"a\r\n".to_vec(), "one line", ""),
            (b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec(), "text\n", ""),
            (euc("한글\r\n"), "", ""),
            (Vec::new(), "a\n", ""),
        ] {
            std::fs::write(&path, &before).unwrap();
            let item = json!({ "path": path.display().to_string(), "content": content });
            let result = write_item(&item);
            assert!(!result.is_error, "{result:?}");
            let text = result.content[0]["text"].as_str().unwrap();
            let structured = result.structured.as_ref().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), content.as_bytes());
            assert_eq!(
                structured["converted"].as_str().unwrap_or_default(),
                converted
            );
            assert_eq!(text.ends_with(')'), !converted.is_empty(), "{text}");
            assert!(text.contains(converted), "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn rewrite_keeps_the_line_ends_of_the_file() {
        let dir = make_temp_dir("rust-fs-mcp-write-line-ends");
        let path = dir.join("a.txt");
        for (before, content, after) in [
            ("a\r\nb\r\n", "x\ny\n", "x\r\ny\r\n"),
            ("a\r\n", "x\ny", "x\r\ny"),
            ("a\r\nb\r\nc\n", "x\ny\n", "x\r\ny\r\n"),
            ("a\nb\n", "x\ny\n", "x\ny\n"),
            // 보낸 줄 끝이 이기는 내용
            ("a\nb\n", "x\r\ny\r\n", "x\r\ny\r\n"),
            ("a\r\nb\r\n", "x\r\ny\n", "x\r\ny\n"),
            ("a\r\n", "#!/bin/sh\nx\n", "#!/bin/sh\nx\n"),
            // 줄 끝을 알 수 없는 원본
            ("one line", "x\ny\n", "x\ny\n"),
            ("", "x\ny\n", "x\ny\n"),
        ] {
            std::fs::write(&path, before).unwrap();
            let result =
                write_item(&json!({ "path": path.display().to_string(), "content": content }));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), after, "{before:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn append_to_an_undecodable_file_is_refused() {
        let dir = make_temp_dir("rust-fs-mcp-append-unknown");
        let path = dir.join("a.txt");
        let text = path.display().to_string();
        std::fs::write(&path, b"caf\xE9\n").unwrap();
        for content in ["é\n", "한\n"] {
            let refused = write_items(json!([
                { "path": text, "content": content, "mode": "append" }
            ]));
            assert!(refused.is_error, "{refused:?}");
            let reason = refused.content[0]["text"].as_str().unwrap();
            assert!(reason.contains("is not valid UTF-8, UTF-16, or EUC-KR text"));
            assert_eq!(std::fs::read(&path).unwrap(), b"caf\xE9\n");
        }
        // ASCII 는 어느 인코딩에서도 같은 바이트
        let result = write_items(json!([{ "path": text, "content": "x\n", "mode": "append" }]));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read(&path).unwrap(), b"caf\xE9\nx\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn the_name_on_disk_keeps_its_case() {
        let dir = make_temp_dir("rust-fs-mcp-name-case");
        let path = dir.join("ReadMe.TXT");
        let typed = dir.join("readme.txt").display().to_string();
        // 대체 스트림이 있으면 교체 방식이 달라진다
        for stream in [false, true] {
            std::fs::write(&path, "one\n").unwrap();
            if stream {
                std::fs::write(format!("{}:meta", path.display()), "meta").unwrap();
            }
            let results = [
                write_items(json!([{ "path": typed, "content": "two\n" }])),
                handle_replace_text_block(&json!({ "items": [
                    { "file_path": typed, "old_string": "two", "new_string": "three" }
                ] })),
                handle_replace_pattern_in_files(&json!({ "items": [
                    { "file_path": typed, "pattern": "three", "replacement": "four" }
                ] })),
            ];
            for result in results {
                assert!(!result.is_error, "{result:?}");
            }
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "four\n");
            assert_eq!(names_in(&dir), ["ReadMe.TXT"]);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn an_alternate_stream_is_written_without_leftovers() {
        let dir = make_temp_dir("rust-fs-mcp-stream-write");
        let path = dir.join("a.txt");
        let stream = format!("{}:st", path.display());
        std::fs::write(&path, "main\n").unwrap();
        // 새 스트림, 짧아지는 교체, 편집
        for content in ["one long line\n", "one\n"] {
            let result = write_items(json!([{ "path": stream, "content": content }]));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read_to_string(&stream).unwrap(), content);
        }
        let result = handle_replace_text_block(&json!({ "items": [
            { "file_path": stream, "old_string": "one", "new_string": "two" }
        ] }));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&stream).unwrap(), "two\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "main\n");
        assert_eq!(names_in(&dir), ["a.txt"]);

        // 본 파일과 스트림은 같은 잠금
        let [main, side] = [path.clone(), PathBuf::from(&stream)].map(Target::resolve);
        assert_eq!(main.key, side.key);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn stale_read_is_not_committed() {
        let dir = make_temp_dir("rust-fs-mcp-commit-stale");
        let path = dir.join("a.txt");
        std::fs::write(&path, "read").unwrap();
        let stamp = FileStamp::of(&std::fs::metadata(&path).unwrap());
        std::fs::write(&path, "changed by another program").unwrap();
        let error = commit_file(&path, b"mine", Some(&stamp)).unwrap_err();
        assert!(error.to_string().contains("changed on disk"), "{error}");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "changed by another program"
        );
        std::fs::remove_file(&path).unwrap();
        assert!(commit_file(&path, b"mine", Some(&stamp)).is_err());
        assert!(!path.exists());
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn hard_links_stay_joined() {
        let dir = make_temp_dir("rust-fs-mcp-commit-hardlink");
        let first = dir.join("first.txt");
        let second = dir.join("second.txt");
        std::fs::write(&first, "one long line\n").unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        let result = write_items(json!([
            { "path": first.display().to_string(), "content": "two\n" }
        ]));
        assert!(!result.is_error, "{result:?}");
        assert_eq!(std::fs::read_to_string(&second).unwrap(), "two\n");
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn acl_streams_attributes_and_creation_time_survive_an_edit() {
        use std::os::windows::fs::{FileTimesExt, MetadataExt};
        use std::process::Command;
        let dir = make_temp_dir("rust-fs-mcp-commit-identity");
        let run = |tool: &str, path: &Path, args: &[&str]| {
            let output = Command::new(tool).arg(path).args(args).output().unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        let created = UNIX_EPOCH + Duration::from_secs(1_262_304_000);
        for (kind, attribute) in [
            ("plain", 0),
            ("grant", 0),
            ("own-acl", 0),
            ("low-label", 0),
            ("stream", 0),
            ("hidden", 0x2),
            ("system", 0x4),
            ("not-indexed", 0x2000),
            ("compressed", 0x800),
            ("sparse", 0x200),
        ] {
            // 1. 원본
            let path = dir.join(format!("{kind}.txt"));
            let stream = format!("{}:meta", path.display());
            let old = "one\n".repeat(3_000);
            std::fs::write(&path, &old).unwrap();
            if kind == "stream" {
                std::fs::write(&stream, "meta").unwrap();
            }
            let everyone = "*S-1-1-0";
            match kind {
                "grant" => run("icacls", &path, &["/grant", &format!("{everyone}:R")]),
                "own-acl" => run(
                    "icacls",
                    &path,
                    &["/inheritance:r", "/grant:r", &format!("{everyone}:F")],
                ),
                "low-label" => run("icacls", &path, &["/setintegritylevel", "L"]),
                "hidden" => run("attrib", &path, &["+h"]),
                "system" => run("attrib", &path, &["+s"]),
                "not-indexed" => run("attrib", &path, &["+i"]),
                "compressed" => run("compact", &path, &["/c"]),
                "sparse" => {
                    let text = path.display().to_string();
                    let mut fsutil = Command::new("fsutil");
                    fsutil.args(["sparse", "setflag", &text]).output().unwrap();
                    String::new()
                }
                _ => String::new(),
            };
            let file = OpenOptions::new().write(true).open(&path).unwrap();
            file.set_times(fs::FileTimes::new().set_created(created))
                .unwrap();
            drop(file);
            let before = std::fs::metadata(&path).unwrap().file_attributes();
            // 이 볼륨이 지원하지 않는 속성
            if before & attribute != attribute {
                continue;
            }
            let acl = run("icacls", &path, &[]);

            // 2. 교체와 비교 (열려 있던 핸들에 옛 내용이 남으면 이름 교체)
            let mut reader = File::open(&path).unwrap();
            let result = write_items(json!([
                { "path": path.display().to_string(), "content": "two\n" }
            ]));
            assert!(!result.is_error, "{result:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
            let mut seen = String::new();
            reader.read_to_string(&mut seen).unwrap();
            assert!(seen == old, "{kind}: written in place");
            let after = std::fs::metadata(&path).unwrap();
            assert_eq!(after.file_attributes() | 0x20, before | 0x20, "{kind}");
            assert_eq!(after.created().unwrap(), created, "{kind}");
            assert_eq!(run("icacls", &path, &[]), acl, "{kind}");
            let kept = std::fs::read_to_string(&stream).ok();
            assert_eq!(kept.is_some(), kind == "stream", "{kind}: {kept:?}");
        }
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn what_cannot_be_copied_is_written_in_place() {
        // 공유 없이 열린 스트림은 사본을 막는다
        let dir = make_temp_dir("rust-fs-mcp-commit-uncopied");
        let path = dir.join("a.txt");
        let stream = format!("{}:meta", path.display());
        std::fs::write(&path, "old\n").unwrap();
        std::fs::write(&stream, "meta").unwrap();
        let mut options = OpenOptions::new();
        let holder = options.read(true).share_mode(0).open(&stream).unwrap();
        let metadata = std::fs::metadata(&path).unwrap();
        let current = File::open(&path).unwrap();
        let copy = stage_copy(&path, (&current, &metadata), b"new\n");
        assert!(!matches!(copy, Ok(Some(_))), "the stream was dropped");
        drop((copy, current));
        let result = write_items(json!([
            { "path": path.display().to_string(), "content": "new\n" }
        ]));
        assert!(!result.is_error, "{result:?}");
        drop(holder);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(std::fs::read_to_string(&stream).unwrap(), "meta");
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn only_a_leftover_with_its_original_is_swept() {
        let dir = make_temp_dir("rust-fs-mcp-sweep");
        let long = format!("{}.txt", "n".repeat(100));
        let twin = format!("{}.txt", "n".repeat(101));
        for name in ["a.txt", "live.txt", "torn.txt", &long] {
            std::fs::write(dir.join(name), "now").unwrap();
        }
        let old = SystemTime::now() - LEFTOVER_AGE * 2;
        let leave = |name: &str, aged: bool| {
            let (mut staged, file) = stage(&dir.join(name), b"left").unwrap();
            staged.keep = true;
            if aged {
                file.set_modified(old).unwrap();
            }
            drop(file);
            staged
        };
        let gone = [leave("a.txt", true), leave(&long, true)];
        // 새 파일, 원본 없음, 앞부분만 같은 이름, 사용 중, 제자리 쓰기의 사본
        let live = leave("live.txt", true);
        let held = File::open(&live.path).unwrap();
        held.try_lock().unwrap();
        let mut torn = leave("torn.txt", true);
        torn.protect();
        let kept = [
            leave("a.txt", false),
            leave("missing.txt", true),
            leave(&twin, true),
            live,
            torn,
        ];
        let foreign = dir.join(".a.txt.notes.fsmcp.tmp");
        std::fs::File::create(&foreign)
            .unwrap()
            .set_modified(old)
            .unwrap();

        // 1. 간격마다 한 번
        let start = Instant::now();
        start_sweep(&dir, start).unwrap().join().unwrap();
        assert!(gone.iter().all(|staged| !staged.path.exists()));
        for staged in &kept {
            assert!(staged.path.exists(), "{}", staged.path.display());
        }
        assert!(foreign.exists());
        assert!(start_sweep(&dir, start + LEFTOVER_AGE / 2).is_none());

        // 2. 다음 간격에 풀린 파일 정리
        drop(held);
        let next = start_sweep(&dir, start + LEFTOVER_AGE).unwrap();
        next.join().unwrap();
        assert!(!kept[3].path.exists());
        assert!(kept[1].path.exists() && kept[4].path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn a_temp_file_that_cannot_be_renamed_does_not_stop_the_write() {
        // 삭제 공유 없는 핸들이 삭제 권한 없는 폴더처럼 이름 변경을 막는다
        let dir = make_temp_dir("rust-fs-mcp-commit-norename");
        let path = dir.join("a.txt");
        std::fs::write(&path, "old content").unwrap();
        let (mut staged, file) = stage(&path, b"new").unwrap();
        drop(file);
        let mut options = OpenOptions::new();
        let holder = options
            .read(true)
            .share_mode(1 | 2)
            .open(&staged.path)
            .unwrap();
        overwrite(&path, b"new", None, Some(&mut staged)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        drop((holder, staged));
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn failed_overwrite_keeps_both_contents() {
        // 삭제 공유 없는 핸들은 교체를, 범위 잠금은 제자리 쓰기를 막는다
        let dir = make_temp_dir("rust-fs-mcp-commit-fallback");
        let path = dir.join("a.txt");
        std::fs::write(&path, "old content").unwrap();
        let holder = OpenOptions::new()
            .read(true)
            .share_mode(1 | 2)
            .open(&path)
            .unwrap();
        holder.lock().unwrap();
        let item = json!([{ "path": path.display().to_string(), "content": "new" }]);
        let blocked = write_items(item.clone());
        assert!(blocked.is_error, "{blocked:?}");
        let text = blocked.content[0]["text"].as_str().unwrap();
        assert!(text.contains("new content is kept in"), "{text}");
        let kept = temp_files(&dir);
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert_eq!(std::fs::read_to_string(&kept[0]).unwrap(), "new");
        holder.unlock().unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old content");
        std::fs::remove_file(&kept[0]).unwrap();

        let written = write_items(item);
        assert!(!written.is_error, "{written:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new");
        assert!(temp_files(&dir).is_empty());
        drop(holder);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn an_open_reader_keeps_the_whole_old_content() {
        // 이름 교체의 증거: 제자리 쓰기로 물러나면 열려 있던 핸들에 새 내용이 보인다
        let dir = make_temp_dir("rust-fs-mcp-commit-swap");
        let path = dir.join("a.txt");
        let text = path.display().to_string();
        let old = "one\n".repeat(400);
        for stream in [false, cfg!(windows)] {
            for tool in [
                "write-file",
                "replace-text-block",
                "edit-lines-by-number",
                "replace-pattern-in-files",
            ] {
                std::fs::write(&path, &old).unwrap();
                if stream {
                    std::fs::write(format!("{text}:meta"), "meta").unwrap();
                }
                let mut reader = File::open(&path).unwrap();
                let result = match tool {
                    "write-file" => write_items(json!([{ "path": text, "content": "two\n" }])),
                    "replace-text-block" => handle_replace_text_block(&json!({ "items": [{
                        "file_path": text, "old_string": old, "new_string": "two\n"
                    }] })),
                    "edit-lines-by-number" => handle_edit_lines_by_number(&json!({ "items": [{
                        "file_path": text, "start_line": 1, "end_line": 400, "replacement": "two"
                    }] })),
                    _ => handle_replace_pattern_in_files(&json!({ "items": [{
                        "file_path": text, "pattern": "(one\\n)+", "replacement": "two\n"
                    }] })),
                };
                assert!(!result.is_error, "{tool}: {result:?}");
                assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n", "{tool}");
                let mut seen = String::new();
                reader.read_to_string(&mut seen).unwrap();
                assert_eq!(seen, old, "{tool}, stream {stream}");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn a_name_of_any_length_is_replaced() {
        let dir = make_temp_dir("rust-fs-mcp-commit-names");
        for length in 1..=17 {
            let path = dir.join("가".repeat(length));
            std::fs::write(&path, "old").unwrap();
            commit_file(&path, b"new", None).unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"new", "{length}");
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), length);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn writing_to_a_folder_says_so() {
        let dir = make_temp_dir("rust-fs-mcp-write-folder");
        let folder = dir.join("sub");
        std::fs::create_dir_all(&folder).unwrap();
        for mode in ["rewrite", "append"] {
            let path = folder.display().to_string();
            let result = write_items(json!([{ "path": path, "content": "x", "mode": mode }]));
            let text = result.content[0]["text"].as_str().unwrap();
            assert!(result.is_error, "{text}");
            assert!(text.contains("Path is a directory: "), "{text}");
        }
        assert!(temp_files(&dir).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

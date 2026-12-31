//! shared.rs
//! tools::fs::shared
//!
//! Item readers, touched-path extractors, path write locks, and the text file state shared by the fs handlers.
//! A write lock covers one real file across threads and across servers, from the read to the commit.
//!

use crate::core::config::describe_nearby;
use crate::core::encoding::{decode_bytes, encode_text};
use encoding_rs::{Encoding, UTF_8};
use serde_json::{Value, json};
use std::borrow::Cow;
use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

const UTF8_BOM: char = '\u{FEFF}';
// 잠금 대기 상한
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(30);
// 편집과 이어 쓰기를 거부하는 까닭
pub(super) const NOT_TEXT: &str = "is not valid UTF-8, UTF-16, or EUC-KR text; refusing to edit";
// 파일 심링크 추적 상한
const MAX_LINK_HOPS: usize = 32;

// 0-1. Path write lock state --------------------------------------------------
// 쓰기 중인 파일의 실제 경로 키 집합 (보유 수가 작아 Vec 선형 탐색)
static PATH_LOCKS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static PATH_LOCKS_FREED: Condvar = Condvar::new();

// 쓰기 대상: path 는 요청 경로, real 은 파일 심링크를 푼 경로, key 는 폴더의 정션까지 푼 잠금 키,
// content 는 대체 스트림까지 구분한 내용 키 (key 는 스트림끼리 같아 내용 구분에 못 씀)
#[derive(Clone)]
pub(super) struct Target {
    pub(super) path: PathBuf,
    pub(super) real: PathBuf,
    pub(super) key: String,
    pub(super) content: String,
}
impl Target {
    pub(super) fn resolve(path: PathBuf) -> Self {
        let mut real = path.clone();
        let mut keyed = path.clone();
        for _ in 0..MAX_LINK_HOPS {
            // 1. 있는 폴더까지만 푼다. 파일을 canonicalize 하면 rename 으로 막 바뀐 옛 파일의
            //    삭제 경로(\$Extend\$Deleted)가 돌아올 수 있다.
            let folder = real.ancestors().skip(1).find_map(|ancestor| {
                let resolved = fs::canonicalize(ancestor).ok()?;
                Some((resolved, real.strip_prefix(ancestor).ok()?))
            });
            let Some((folder, rest)) = folder else {
                break;
            };
            keyed = folder.join(rest);

            // 2. 파일 심링크는 가리키는 파일로
            if !fs::symlink_metadata(&real).is_ok_and(|metadata| metadata.is_symlink()) {
                break;
            }
            let Ok(link) = fs::read_link(&real) else {
                break;
            };
            keyed.pop();
            real = keyed.join(link);
        }
        // 대체 스트림(이름:스트림)은 본 파일과 같은 잠금
        let name = keyed.file_name().unwrap_or_default().to_string_lossy();
        let name = name.to_lowercase();
        let stream = name.split_once(':').filter(|_| cfg!(windows));
        if let Some((base, _)) = stream {
            keyed.set_file_name(base);
        }
        let key = keyed.to_string_lossy();
        let key = if cfg!(windows) {
            key.to_lowercase()
        } else {
            key.into_owned()
        };

        // 이름 없는 스트림(이름::$DATA)은 본 파일의 내용
        let stream = stream.map_or("", |(_, stream)| {
            stream.strip_suffix(":$data").unwrap_or(stream)
        });
        let content = match stream {
            "" => key.clone(),
            stream => format!("{key}:{stream}"),
        };
        Self {
            path,
            real,
            key,
            content,
        }
    }
}
// 파일 변경 경로 잠금 guard: Drop 에서 서버 간 잠금, 키 순으로 반납하고 대기자를 깨운다
pub(super) struct PathLock {
    keys: Vec<String>,
    servers: Vec<native::ServerLock>,
}
impl Drop for PathLock {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        self.servers.clear();
        let mut held = PATH_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
        held.retain(|key| !self.keys.contains(key));
        drop(held);
        PATH_LOCKS_FREED.notify_all();
    }
}

// 1. Item readers -------------------------------------------------------------
pub(super) fn read_items(args: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(paths) = args.get("paths").and_then(Value::as_array) {
        items.extend(
            paths
                .iter()
                .filter_map(Value::as_str)
                .map(|path| json!({ "path": path })),
        );
    }
    if let Some(raw_items) = args.get("items").and_then(Value::as_array) {
        items.extend(raw_items.iter().cloned());
    }
    items
}
pub(super) fn usize_field(value: &Value, key: &str, default: usize) -> usize {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(default)
}
// 2. Mutation touched paths ---------------------------------------------------
// Mutation 배치의 독립성 판정에 쓰이는 touched-path 추출기(go pathTouched 계열 대응).
// 필수 키가 없으면 빈 벡터를 돌려줘 순차 폴백을 유도한다.
fn string_field_vec(item: &Value, keys: &[&str], required: &str) -> Vec<String> {
    if item.get(required).and_then(Value::as_str).is_none() {
        return Vec::new();
    }
    keys.iter()
        .filter_map(|key| item.get(*key).and_then(Value::as_str).map(str::to_string))
        .collect()
}
pub(super) fn path_touched(item: &Value) -> Vec<String> {
    string_field_vec(item, &["path"], "path")
}
pub(super) fn write_touched(item: &Value) -> Vec<String> {
    string_field_vec(item, &["path", "content_path"], "path")
}
pub(super) fn transfer_touched(item: &Value) -> Vec<String> {
    let touched = string_field_vec(item, &["source", "destination"], "source");
    if touched.len() < 2 {
        return Vec::new();
    }
    touched
}
pub(super) fn edit_touched(item: &Value) -> Vec<String> {
    string_field_vec(
        item,
        &["file_path", "old_string_path", "new_string_path"],
        "file_path",
    )
}
pub(super) fn edit_lines_touched(item: &Value) -> Vec<String> {
    string_field_vec(item, &["file_path", "replacement_path"], "file_path")
}
// 3. Parent directory and line count ------------------------------------------
pub(super) fn ensure_parent_dir(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };

    fs::create_dir_all(parent)
        .map_err(|error| format!("Failed to create {}: {error}", parent.display()))
}
// 반환 윈도우(슬라이스 내용) 기준 라인 수: 개행 수 + 마지막 줄이 개행으로 끝나지 않으면 +1.
pub(super) fn window_line_count(content: &str) -> usize {
    let breaks = memchr::memchr_iter(b'\n', content.as_bytes()).count();
    breaks + usize::from(!content.is_empty() && !content.ends_with('\n'))
}
// 4. Open-first file access ---------------------------------------------------
pub(super) enum OpenFailure {
    Missing,
    Directory,
    Unreadable(io::Error),
}
// 열기 1회 판정 (stat 재오픈 제거)
pub(super) fn open_regular_file(path: &Path) -> Result<(fs::File, fs::Metadata), OpenFailure> {
    let opened = fs::File::open(path).and_then(|file| {
        let metadata = file.metadata()?;
        Ok((file, metadata))
    });
    match opened {
        Ok((_, metadata)) if metadata.is_dir() => Err(OpenFailure::Directory),
        Ok(opened) => Ok(opened),
        // 열기 실패 분류
        Err(open_error) => match fs::metadata(path) {
            Err(_) => Err(OpenFailure::Missing),
            Ok(metadata) if metadata.is_dir() => Err(OpenFailure::Directory),
            Ok(_) => Err(OpenFailure::Unreadable(open_error)),
        },
    }
}
// 5. Path write locks ---------------------------------------------------------
// 같은 파일의 동시 요청을 읽기부터 쓰기까지 직렬화한다. 프로세스 안 키는 한 번에 모두 잡고,
// 서버 간 잠금은 키 순서로 잡아 교착이 없다. 기한 안에 못 잡으면 아무것도 쥐지 않고 오류를 낸다.
pub(super) fn lock_targets(targets: &[&Target], wait: Duration) -> Result<PathLock, String> {
    let deadline = Instant::now() + wait;
    let mut ordered = targets.to_vec();
    ordered.sort_by(|left, right| left.key.cmp(&right.key));
    ordered.dedup_by(|left, right| left.key == right.key);
    let mut lock = PathLock {
        keys: Vec::new(),
        servers: Vec::new(),
    };
    let busy = |target: &Target| {
        format!(
            "Timed out after {:.1} s waiting for the write lock on {}; another edit or another rust-fs-mcp server is still writing it, nothing was written, retry",
            wait.as_secs_f64(),
            target.path.display()
        )
    };

    // 1. 프로세스 안 키
    let mut held = PATH_LOCKS.lock().unwrap_or_else(PoisonError::into_inner);
    while let Some(target) = ordered.iter().find(|target| held.contains(&target.key)) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(busy(target));
        }
        held = PATH_LOCKS_FREED
            .wait_timeout(held, left)
            .unwrap_or_else(PoisonError::into_inner)
            .0;
    }
    lock.keys = ordered.iter().map(|target| target.key.clone()).collect();
    held.extend(lock.keys.iter().cloned());
    drop(held);

    // 2. 서버 간 잠금 (지원하지 않는 환경은 커밋 직전 재확인만 남는다)
    for target in ordered {
        match native::ServerLock::acquire(target, deadline, &lock.servers) {
            Ok(server) => lock.servers.extend(server),
            Err(_) => return Err(busy(target)),
        }
    }
    Ok(lock)
}
// 6. Text file state ----------------------------------------------------------
// 판독 시점 크기와 수정 시각
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}
impl FileStamp {
    pub(super) fn of(metadata: &fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
    // 같은 파일의 다른 스트림을 쓴 뒤의 수정 시각 (길이가 다르면 다른 프로그램의 쓰기)
    pub(super) fn follow_sibling(&mut self, metadata: &fs::Metadata) {
        if self.len == metadata.len() {
            self.modified = metadata.modified().ok();
        }
    }
}
// 편집 중인 파일 하나의 메모리 상태 (UTF-8 BOM 문자는 본문에서 분리)
pub(super) struct FileState {
    pub(super) path: PathBuf,
    pub(super) real: PathBuf,
    pub(super) key: String,
    pub(super) display: String,
    pub(super) encoding: &'static Encoding,
    pub(super) bom: bool,
    pub(super) bom_char: bool,
    pub(super) current: String,
    pub(super) changed: bool,
    // 지금 본문을 인코딩한 바이트 수 (BOM 포함)
    pub(super) encoded_len: usize,
    pub(super) stamp: FileStamp,
}
impl FileState {
    pub(super) fn load(target: Target, max_bytes: Option<u64>) -> Result<Self, String> {
        let Target {
            path, real, key, ..
        } = target;
        let (mut file, metadata) = match open_regular_file(&real) {
            Ok(opened) => opened,
            Err(OpenFailure::Missing) => {
                return Err(format!(
                    "Path does not exist: {}{}",
                    path.display(),
                    describe_nearby(&path)
                ));
            }
            Err(OpenFailure::Directory) => {
                return Err(format!("Path is a directory: {}", path.display()));
            }
            Err(OpenFailure::Unreadable(error)) => {
                return Err(format!("Failed to read {}: {error}", path.display()));
            }
        };
        if let Some(limit) = max_bytes
            && metadata.len() > limit
        {
            return Err(format!(
                "{} is {} bytes; replace-pattern-in-files edits files up to {} MiB",
                path.display(),
                metadata.len(),
                limit >> 20
            ));
        }
        // 열린 핸들 판독 (기록 전 해제)
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        let read = file.read_to_end(&mut bytes);
        drop(file);
        read.map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        let encoded_len = bytes.len();

        // 레거시 인코딩 보존 디코드
        let decoded = decode_bytes(bytes);
        if decoded.lossy {
            return Err(format!("{} {NOT_TEXT}", path.display()));
        }
        // UTF-8 BOM 문자 분리 (첫 줄 교체·^ 매치에서 보존)
        let mut current = decoded.text;
        let bom_char = current.starts_with(UTF8_BOM);
        if bom_char {
            current.drain(..UTF8_BOM.len_utf8());
        }
        Ok(Self {
            display: path.display().to_string(),
            path,
            real,
            key,
            encoding: decoded.encoding,
            bom: decoded.bom,
            bom_char,
            current,
            changed: false,
            encoded_len,
            stamp: FileStamp::of(&metadata),
        })
    }
    pub(super) fn encode(&self) -> Result<Cow<'_, [u8]>, String> {
        let encoded = if self.bom_char {
            let mut body = String::with_capacity(self.current.len() + UTF8_BOM.len_utf8());
            body.push(UTF8_BOM);
            body.push_str(&self.current);
            encode_text(&body, self.encoding, self.bom).map(|bytes| Cow::Owned(bytes.into_owned()))
        } else {
            encode_text(&self.current, self.encoding, self.bom)
        };
        encoded.map_err(|error| format!("Failed to encode {}: {error}", self.display))
    }
    // 정렬된 비겹침 구간을 한 번에 바꾼다. 인코딩할 수 없는 글이 있으면 본문을 그대로 둔다.
    pub(super) fn splice(&mut self, edits: &[(usize, usize, &str)]) -> Result<(), String> {
        // 1. 바뀌는 구간만 인코딩 검증
        let mut added = 0usize;
        let mut removed = 0usize;
        for (start, end, insert) in edits {
            let encoded = encode_text(insert, self.encoding, false)
                .map_err(|error| format!("Failed to encode {}: {error}", self.display))?;
            added += encoded.len();
            removed += encode_text(&self.current[*start..*end], self.encoding, false)
                .map_or(0, |bytes| bytes.len());
        }

        // 2. 본문 반영
        if let [(start, end, insert)] = edits {
            self.current.replace_range(*start..*end, insert);
        } else {
            let mut edited = String::with_capacity(self.current.len() + added);
            let mut last = 0usize;
            for (start, end, insert) in edits {
                edited.push_str(&self.current[last..*start]);
                edited.push_str(insert);
                last = *end;
            }
            edited.push_str(&self.current[last..]);
            self.current = edited;
        }
        self.encoded_len = (self.encoded_len + added).saturating_sub(removed);
        self.changed = true;
        Ok(())
    }
    // 본문 맨 앞에 들어온 BOM 문자를 상태로 옮긴다
    pub(super) fn split_bom(&mut self) {
        if !self.bom_char && self.encoding == UTF_8 && self.current.starts_with(UTF8_BOM) {
            self.current.drain(..UTF8_BOM.len_utf8());
            self.bom_char = true;
        }
    }
    // BOM 문자를 본문으로 되돌린다 (BOM 을 직접 가리키는 편집)
    pub(super) fn join_bom(&mut self) {
        if std::mem::take(&mut self.bom_char) {
            self.current.insert(0, UTF8_BOM);
        }
    }
    // UTF-8 무표기 (기존 응답 형태 유지)
    pub(super) fn legacy_label(&self) -> Option<&'static str> {
        (self.encoding != UTF_8).then(|| self.encoding.name())
    }
}
// 7. Line endings -------------------------------------------------------------
pub(super) fn detect_dominant_eol(bytes: &[u8]) -> &'static str {
    let mut crlf = 0usize;
    let mut lf_only = 0usize;
    for index in memchr::memchr_iter(b'\n', bytes) {
        if index > 0 && bytes[index - 1] == b'\r' {
            crlf += 1;
        } else {
            lf_only += 1;
        }
    }
    if crlf >= lf_only && crlf > 0 {
        "\r\n"
    } else {
        "\n"
    }
}
pub(super) fn lf_to_crlf(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = String::with_capacity(value.len() + value.len() / 8);
    let mut last = 0usize;
    for index in memchr::memchr_iter(b'\n', bytes) {
        if index > 0 && bytes[index - 1] == b'\r' {
            continue;
        }
        out.push_str(&value[last..index]);
        out.push_str("\r\n");
        last = index + 1;
    }
    out.push_str(&value[last..]);
    out
}
// 삽입할 글의 줄 끝을 파일 우세 줄 끝에 맞춘다
pub(super) fn adapt_eol(text: &[u8], value: String) -> (String, &'static str) {
    if !value.contains('\n') || memchr::memchr(b'\n', text).is_none() {
        return (value, "raw");
    }
    if detect_dominant_eol(text) == "\r\n" {
        let adapted = lf_to_crlf(&value);
        let mode = if adapted == value {
            "raw"
        } else {
            "lf_to_crlf"
        };
        return (adapted, mode);
    }
    if value.contains("\r\n") {
        return (value.replace("\r\n", "\n"), "crlf_to_lf");
    }
    (value, "raw")
}
// 8. Native file identity and server lock -------------------------------------
// 새 내용이 원본 자리를 차지하는 방법
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Swap {
    // rename 으로 잃는 것이 없음
    Rename,
    // 원본의 사본에 새 내용을 써야 함 (속성, 대체 스트림)
    #[cfg(windows)]
    Copy,
    // 같은 파일에 써야 함 (하드 링크, 옮길 수 없는 정보)
    InPlace,
}
pub(super) use native::{has_name, replace_name, swap_for};
// 서버 빌드가 달라도 같은 이름 해시 (FNV-1a)
pub(super) fn hash_name(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
#[cfg(windows)]
mod native {
    use super::{Swap, Target, hash_name};
    use std::ffi::{OsStr, OsString, c_void};
    use std::fs::{self, File, Metadata, OpenOptions};
    use std::io;
    use std::marker::PhantomData;
    use std::mem::offset_of;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr;
    use std::thread;
    use std::time::{Duration, Instant};

    type Handle = *mut c_void;
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_ABANDONED: u32 = 0x80;
    const WAIT_TIMEOUT: u32 = 0x102;
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_MORE_DATA: i32 = 234;
    const FILE_BASIC_INFO: i32 = 0;
    const FILE_STANDARD_INFO: i32 = 1;
    const FILE_STREAM_INFO: i32 = 7;
    const FILE_RENAME_INFO_EX: i32 = 22;
    // REPLACE_IF_EXISTS, POSIX_SEMANTICS
    const RENAME_OVER_OPEN: u32 = 0x1 | 0x2;
    const FINAL_PATH_UNITS: usize = 1024;
    const DELETE: u32 = 0x0001_0000;
    const OWNER_PART: u32 = 0x1;
    const DACL_PART: u32 = 0x4;
    const LABEL_PART: u32 = 0x10;
    // DACL, 무결성 수준, 리소스 속성, 중앙 정책
    const ACCESS_PARTS: u32 = DACL_PART | LABEL_PART | 0x20 | 0x40;
    // 상속 표시를 그대로 두라는 요청 (DACL, SACL)
    const INHERITED_FLAGS: u64 = 0x0C00 << 16;
    const ATTRIBUTE_READONLY: u32 = 0x1;
    const ATTRIBUTE_ARCHIVE: u32 = 0x20;
    // 쓰기만으로 바뀌는 속성 (READONLY, ARCHIVE, NORMAL)
    const VOLATILE_ATTRIBUTES: u32 = ATTRIBUTE_READONLY | ATTRIBUTE_ARCHIVE | 0x80;
    // 사본에 따로 거는 속성과 제어 코드 (COMPRESSED, SPARSE)
    const CONTROLLED_ATTRIBUTES: [(u32, u32); 2] = [(0x800, 0x0009_C040), (0x200, 0x0009_00C4)];
    // 대체 스트림 목록 버퍼 상한 (8바이트 단위)
    const STREAM_WORDS_MAX: usize = 1 << 20;

    // FILE_BASIC_INFO 배치 (0 은 그대로 둠)
    #[repr(C)]
    #[derive(Default)]
    struct BasicInfo {
        created: i64,
        accessed: i64,
        written: i64,
        changed: i64,
        attributes: u32,
    }
    // FILE_STANDARD_INFO 배치
    #[repr(C)]
    #[derive(Default)]
    struct StandardInfo {
        allocation_size: i64,
        end_of_file: i64,
        links: u32,
        delete_pending: u8,
        directory: u8,
    }
    // FILE_RENAME_INFO 앞부분 (이름은 name 자리부터 이어짐)
    #[repr(C)]
    struct RenameHead {
        flags: u32,
        root: Handle,
        name_bytes: u32,
        name: [u16; 1],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateMutexW(attributes: *const c_void, initial_owner: i32, name: *const u16) -> Handle;
        fn OpenMutexW(access: u32, inherit: i32, name: *const u16) -> Handle;
        fn ReleaseMutex(mutex: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, milliseconds: u32) -> u32;
        fn GetFileInformationByHandleEx(
            file: Handle,
            class: i32,
            info: *mut c_void,
            size: u32,
        ) -> i32;
        fn SetFileInformationByHandle(
            file: Handle,
            class: i32,
            info: *const c_void,
            size: u32,
        ) -> i32;
        fn GetFinalPathNameByHandleW(file: Handle, path: *mut u16, length: u32, flags: u32) -> u32;
        fn DeviceIoControl(
            device: Handle,
            code: u32,
            input: *const c_void,
            input_size: u32,
            output: *mut c_void,
            output_size: u32,
            returned: *mut u32,
            overlapped: *mut c_void,
        ) -> i32;
    }
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetKernelObjectSecurity(
            handle: Handle,
            requested: u32,
            descriptor: *mut c_void,
            length: u32,
            needed: *mut u32,
        ) -> i32;
        fn SetKernelObjectSecurity(handle: Handle, parts: u32, descriptor: *const c_void) -> i32;
    }

    // 실제 경로별 이름 있는 뮤텍스. 소유가 스레드에 묶이므로 !Send, 소유 프로세스가 죽으면 OS 가 푼다.
    pub(in crate::tools::fs) struct ServerLock {
        mutex: OwnedHandle,
        _thread_bound: PhantomData<*const ()>,
    }
    impl ServerLock {
        // Ok(None): 이름 있는 뮤텍스를 만들 수 없는 환경, Err: 기한 초과
        pub(super) fn acquire(
            target: &Target,
            deadline: Instant,
            _held: &[Self],
        ) -> io::Result<Option<Self>> {
            // 1. 이름
            let hash = hash_name(&target.key);
            let name: Vec<u16> = format!("Global\\rust-fs-mcp-write-{hash:016x}")
                .encode_utf16()
                .chain([0])
                .collect();

            // 2. 생성 또는 열기 (권한이 다른 서버가 보유하면 사라질 때까지 재시도)
            let mut refused = false;
            let mutex = loop {
                // SAFETY: name 은 NUL 종료, 호출 동안 유효
                let mut raw = unsafe { CreateMutexW(ptr::null(), 0, name.as_ptr()) };
                if raw.is_null() {
                    // SAFETY: 위와 같음
                    raw = unsafe { OpenMutexW(SYNCHRONIZE, 0, name.as_ptr()) };
                }
                if !raw.is_null() {
                    // SAFETY: 방금 받은 유효 핸들, 소유권 이전
                    break unsafe { OwnedHandle::from_raw_handle(raw) };
                }
                let held = io::Error::last_os_error().raw_os_error() == Some(ERROR_ACCESS_DENIED);
                if !held && refused {
                    return Ok(None);
                }
                refused = !held;
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                thread::sleep(Duration::from_millis(5));
            };

            // 3. 소유 획득 (죽은 소유자의 뮤텍스 포함)
            let left = deadline.saturating_duration_since(Instant::now());
            let millis = u32::try_from(left.as_millis()).unwrap_or(u32::MAX - 1);
            // SAFETY: 소유 중인 유효 뮤텍스 핸들
            match unsafe { WaitForSingleObject(mutex.as_raw_handle(), millis) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Some(Self {
                    mutex,
                    _thread_bound: PhantomData,
                })),
                WAIT_TIMEOUT => Err(io::ErrorKind::TimedOut.into()),
                _ => Ok(None),
            }
        }
    }
    impl Drop for ServerLock {
        fn drop(&mut self) {
            // SAFETY: 이 스레드가 소유한 뮤텍스 (!Send)
            unsafe { ReleaseMutex(self.mutex.as_raw_handle()) };
        }
    }
    // 디스크의 파일 이름이 요청 표기와 글자까지 같은지 (알 수 없으면 거짓)
    pub(in crate::tools::fs) fn has_name(file: &File, name: &OsStr) -> bool {
        let mut units = [0u16; FINAL_PATH_UNITS];
        // SAFETY: 유효 파일 핸들, 버퍼 길이 일치
        let length = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                units.as_mut_ptr(),
                FINAL_PATH_UNITS as u32,
                0,
            )
        } as usize;
        // 0 은 실패, 버퍼보다 길면 필요한 길이
        let path = units.get(..length).map(OsString::from_wide);
        path.is_some_and(|path| Path::new(&path).file_name() == Some(name))
    }
    // 열려 있는 to 의 이름을 한 번에 넘겨받는다. fs::rename 은 이때 늘 거부되는 MoveFileExW 부터 불러 느리다.
    pub(in crate::tools::fs) fn replace_name(from: &Path, to: &Path) -> io::Result<()> {
        // 이 이름 교체를 모르는 파일 시스템, 긴 경로
        rename_over_open(from, to).or_else(|_| fs::rename(from, to))
    }
    fn rename_over_open(from: &Path, to: &Path) -> io::Result<()> {
        // 1. 이름을 붙인 요청 (8바이트 정렬). Win32 는 이름 길이와 별도로 NUL 까지 읽는다.
        let name: Vec<u16> = to.as_os_str().encode_wide().chain([0]).collect();
        let size = offset_of!(RenameHead, name) + size_of_val(name.as_slice());
        let mut words = vec![0u64; size.max(size_of::<RenameHead>()).div_ceil(8)];
        let head = words.as_mut_ptr().cast::<RenameHead>();
        // SAFETY: 정렬된 버퍼가 앞부분과 이름 전체보다 크다
        unsafe {
            (*head).flags = RENAME_OVER_OPEN;
            (*head).name_bytes = size_of_val(&name[..name.len() - 1]) as u32;
            let start = (&raw mut (*head).name).cast::<u16>();
            ptr::copy_nonoverlapping(name.as_ptr(), start, name.len());
        }

        // 2. 교체
        let source = OpenOptions::new().access_mode(DELETE).open(from)?;
        // SAFETY: DELETE 권한의 유효 핸들, 버퍼 크기 일치
        let is_renamed = unsafe {
            SetFileInformationByHandle(
                source.as_raw_handle(),
                FILE_RENAME_INFO_EX,
                words.as_ptr().cast(),
                size_of_val(words.as_slice()) as u32,
            )
        } != 0;
        if is_renamed {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
    // 원본에만 있는 것을 새 파일에 옮기고 다시 읽어 견준다. copied 는 staged 가 원본의 사본인지.
    pub(in crate::tools::fs) fn swap_for(
        path: &Path,
        (current, metadata): (&File, &Metadata),
        staged: &File,
        copied: bool,
    ) -> Swap {
        // 1. 하드 링크, 읽기 전용 (제자리 열기가 거부)
        let mut standard = StandardInfo::default();
        // SAFETY: 유효 파일 핸들, 구조체 크기 일치
        let known = unsafe {
            GetFileInformationByHandleEx(
                current.as_raw_handle(),
                FILE_STANDARD_INFO,
                (&raw mut standard).cast(),
                size_of::<StandardInfo>() as u32,
            )
        } != 0;
        let attributes = metadata.file_attributes();
        if !known || standard.links != 1 || attributes & ATTRIBUTE_READONLY != 0 {
            return Swap::InPlace;
        }

        // 2. 속성, 대체 스트림
        let differing = |staged: &File| {
            let staged = staged.metadata().map(|metadata| metadata.file_attributes());
            staged.map_or(u32::MAX, |staged| {
                (attributes ^ staged) & !VOLATILE_ATTRIBUTES
            })
        };
        let Some(streams) = read_streams(current) else {
            return Swap::InPlace;
        };
        let odd = differing(staged);
        if !copied && (odd != 0 || !streams.is_empty()) {
            return Swap::Copy;
        }

        // 3. 생성 시각과 사본에 안 따라온 속성
        for (attribute, code) in CONTROLLED_ATTRIBUTES {
            if odd & attribute != 0 {
                set_controlled(staged, code, attributes & attribute != 0);
            }
        }
        let basic = BasicInfo {
            created: metadata.creation_time() as i64,
            attributes: if copied {
                attributes | ATTRIBUTE_ARCHIVE
            } else {
                0
            },
            ..BasicInfo::default()
        };
        // SAFETY: 유효 파일 핸들, 구조체 크기 일치
        let is_set = unsafe {
            SetFileInformationByHandle(
                staged.as_raw_handle(),
                FILE_BASIC_INFO,
                (&raw const basic).cast(),
                size_of::<BasicInfo>() as u32,
            )
        } != 0;
        let is_copied =
            !copied || (differing(staged) == 0 && read_streams(staged) == Some(streams));

        // 4. 보안 정보
        if is_set && is_copied && carry_security(path, current, staged) {
            Swap::Rename
        } else {
            Swap::InPlace
        }
    }
    // 결과는 부르는 쪽이 속성을 다시 읽어 판정
    fn set_controlled(file: &File, code: u32, wanted: bool) {
        let state = u16::from(wanted);
        let mut returned = 0u32;
        // SAFETY: 유효 파일 핸들, 입력 2바이트는 호출 동안 유효
        unsafe {
            DeviceIoControl(
                file.as_raw_handle(),
                code,
                (&raw const state).cast(),
                size_of::<u16>() as u32,
                ptr::null_mut(),
                0,
                &mut returned,
                ptr::null_mut(),
            )
        };
    }
    // 본문을 뺀 스트림의 이름과 크기 (None: 목록이 너무 긺)
    fn read_streams(file: &File) -> Option<Vec<(Vec<u8>, u64)>> {
        // 1. 목록
        let mut words = vec![0u64; 128];
        loop {
            // SAFETY: 8바이트 정렬 버퍼, 크기 일치
            let listed = unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FILE_STREAM_INFO,
                    words.as_mut_ptr().cast(),
                    size_of_val(words.as_slice()) as u32,
                )
            } != 0;
            if listed {
                break;
            }
            // 스트림이 없는 파일 시스템
            if io::Error::last_os_error().raw_os_error() != Some(ERROR_MORE_DATA) {
                return Some(Vec::new());
            }
            if words.len() >= STREAM_WORDS_MAX {
                return None;
            }
            words = vec![0u64; words.len() * 4];
        }
        // 첫 항목의 다음 오프셋이 0 이면 본문뿐
        if words[0] as u32 == 0 {
            return Some(Vec::new());
        }

        // 2. 항목: 다음 오프셋 u32, 이름 길이 u32, 크기 u64, 할당 크기 u64, 이름
        let bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
        let mut streams = Vec::new();
        let mut start = 0usize;
        loop {
            let word = words.get(start / 8)?;
            let size = *words.get(start / 8 + 1)?;
            let name = bytes.get(start + 24..start + 24 + (word >> 32) as usize)?;
            // 본문은 "::$DATA"
            if !name.starts_with(b":\0:\0") {
                streams.push((name.to_vec(), size));
            }
            let next = *word as u32 as usize;
            if next == 0 {
                streams.sort();
                return Some(streams);
            }
            start += next;
        }
    }
    // 소유자는 이 계정이 줄 수 있을 때만, 나머지는 모두 같아져야 참
    fn carry_security(path: &Path, current: &File, staged: &File) -> bool {
        // 1. 비교
        let whole = read_security(current, OWNER_PART | ACCESS_PARTS);
        if whole == read_security(staged, OWNER_PART | ACCESS_PARTS) {
            return true;
        }
        let Some(mut descriptor) = whole else {
            return false;
        };
        let access = read_security(current, ACCESS_PARTS);
        let is_same_access = access == read_security(staged, ACCESS_PARTS);

        // 2. 원본을 지울 권한이 없으면 같은 ACL 의 새 파일도 옮기거나 지우지 못한다
        let mut options = OpenOptions::new();
        options.access_mode(DELETE);
        if !is_same_access && options.open(path).is_err() {
            return false;
        }

        // 3. 적용 (상속 표시는 요청 비트가 있어야 남는다)
        descriptor[0] |= (descriptor[0] & INHERITED_FLAGS) >> 2;
        for part in [OWNER_PART, DACL_PART, LABEL_PART] {
            // SAFETY: OS 가 돌려준 자기 상대 서술자, 유효 파일 핸들
            unsafe {
                SetKernelObjectSecurity(staged.as_raw_handle(), part, descriptor.as_ptr().cast())
            };
            // 빈 무결성 수준은 쓰기만 해도 표시가 남아 같아지면 멈춘다
            if read_security(staged, ACCESS_PARTS) == access {
                return true;
            }
        }
        false
    }
    fn read_security(file: &File, parts: u32) -> Option<Vec<u64>> {
        let mut words = vec![0u64; 64];
        loop {
            let size = (words.len() * 8) as u32;
            let mut needed = 0u32;
            // SAFETY: size 바이트 쓰기 가능 버퍼, 유효 파일 핸들
            let read = unsafe {
                GetKernelObjectSecurity(
                    file.as_raw_handle(),
                    parts,
                    words.as_mut_ptr().cast(),
                    size,
                    &mut needed,
                )
            };
            if read != 0 {
                return Some(words);
            }
            if needed <= size {
                return None;
            }
            words = vec![0u64; needed.div_ceil(8) as usize];
        }
    }
}
#[cfg(not(windows))]
mod native {
    use super::{Swap, Target};
    use std::ffi::OsStr;
    use std::fs::{self, File, Metadata, TryLockError};
    use std::io;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;
    use std::thread;
    use std::time::{Duration, Instant};

    // 대상 파일(없으면 가장 가까운 상위 폴더)의 advisory 잠금. 소유 프로세스가 죽으면 OS 가 푼다.
    pub(in crate::tools::fs) struct ServerLock {
        _file: File,
        id: (u64, u64),
    }
    impl ServerLock {
        // Ok(None): 잠금을 지원하지 않는 파일 시스템, Err: 기한 초과
        pub(super) fn acquire(
            target: &Target,
            deadline: Instant,
            held: &[Self],
        ) -> io::Result<Option<Self>> {
            loop {
                let Some(file) = target
                    .real
                    .ancestors()
                    .find_map(|path| File::open(path).ok())
                else {
                    return Ok(None);
                };
                let metadata = file.metadata()?;
                let id = (metadata.dev(), metadata.ino());
                // 같은 호출이 이미 쥔 inode
                if held.iter().any(|lock| lock.id == id) {
                    return Ok(None);
                }
                match file.try_lock() {
                    Ok(()) => {
                        // 대기 중 교체된 inode 재획득
                        let latest = target
                            .real
                            .ancestors()
                            .find_map(|path| fs::metadata(path).ok());
                        if latest.is_some_and(|latest| (latest.dev(), latest.ino()) == id) {
                            return Ok(Some(Self { _file: file, id }));
                        }
                    }
                    Err(TryLockError::WouldBlock) => thread::sleep(Duration::from_millis(2)),
                    Err(TryLockError::Error(_)) => return Ok(None),
                }
                if Instant::now() >= deadline {
                    return Err(io::ErrorKind::TimedOut.into());
                }
            }
        }
    }
    // 이름은 경로로 다시 확인
    pub(in crate::tools::fs) fn has_name(_file: &File, _name: &OsStr) -> bool {
        false
    }
    pub(in crate::tools::fs) fn replace_name(from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
    // 원본에만 있는 것: 하드 링크, 소유자
    pub(in crate::tools::fs) fn swap_for(
        _path: &Path,
        (_, current): (&File, &Metadata),
        staged: &File,
        _copied: bool,
    ) -> Swap {
        let Ok(staged) = staged.metadata() else {
            return Swap::InPlace;
        };
        let owned = (current.uid(), current.gid()) == (staged.uid(), staged.gid());
        if current.nlink() == 1 && owned {
            Swap::Rename
        } else {
            Swap::InPlace
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::make_temp_dir;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn lock_targets_serializes_same_path() {
        let dir = make_temp_dir("rust-fs-mcp-lock-same");
        let path = dir.join("shared.txt");
        let inside = AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..8 {
                let path = path.as_path();
                let inside = &inside;
                scope.spawn(move || {
                    let target = Target::resolve(path.to_path_buf());
                    let _guard = lock_targets(&[&target], LOCK_WAIT).unwrap();
                    assert_eq!(inside.fetch_add(1, Ordering::SeqCst), 0);
                    thread::sleep(Duration::from_millis(2));
                    inside.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn lock_targets_distinct_paths_do_not_block() {
        let dir = make_temp_dir("rust-fs-mcp-lock-distinct");
        let first = dir.join("a.txt");
        let second = dir.join("b.txt");
        let first = Target::resolve(first);
        let held = lock_targets(&[&first], LOCK_WAIT).unwrap();
        let (sender, receiver) = mpsc::channel();
        let worker = thread::spawn(move || {
            let second = Target::resolve(second);
            let _guard = lock_targets(&[&second], LOCK_WAIT).unwrap();
            sender.send(()).unwrap();
        });
        assert!(receiver.recv_timeout(Duration::from_secs(5)).is_ok());
        worker.join().unwrap();
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn lock_targets_empty_returns() {
        let guard = lock_targets(&[], LOCK_WAIT).unwrap();
        assert!(guard.keys.is_empty());
    }
    #[test]
    fn server_lock_wait_ends_with_an_error() {
        // 서버 간 잠금만 다른 스레드가 쥔 상태 (다른 서버와 같은 조건)
        let dir = make_temp_dir("rust-fs-mcp-lock-timeout");
        let path = dir.join("shared.txt");
        std::fs::write(&path, "x").unwrap();
        let target = Target::resolve(path);
        let (ready, waiting) = mpsc::channel();
        let (release, held) = mpsc::channel::<()>();
        let owner = {
            let target = target.clone();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let lock = native::ServerLock::acquire(&target, deadline, &[]).unwrap();
                ready.send(lock.is_some()).unwrap();
                held.recv().unwrap();
            })
        };
        assert!(waiting.recv().unwrap());
        let started = Instant::now();
        let error = lock_targets(&[&target], Duration::from_millis(200))
            .err()
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(
            error.contains("Timed out after 0.2 s") && error.contains("nothing was written"),
            "{error}"
        );
        release.send(()).unwrap();
        owner.join().unwrap();
        // 실패한 대기는 키를 남기지 않는다
        drop(lock_targets(&[&target], Duration::from_secs(5)).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn lf_to_crlf_keeps_existing_pairs() {
        assert_eq!(lf_to_crlf("\na\r\nb\n\n"), "\r\na\r\nb\r\n\r\n");
        assert_eq!(lf_to_crlf("한\r"), "한\r");
    }
    #[test]
    fn dominant_line_end_follows_the_majority() {
        for (text, expected) in [
            ("", "\n"),
            ("\na", "\n"),
            ("a\r\nb\nc\n", "\n"),
            ("\na\r\nb\r\n", "\r\n"),
            // 같은 수면 CRLF
            ("a\r\nb\n", "\r\n"),
        ] {
            assert_eq!(detect_dominant_eol(text.as_bytes()), expected, "{text:?}");
        }
    }
    #[cfg(windows)]
    #[test]
    fn a_lock_this_server_may_not_open_is_waited_for() {
        // 권한이 높은 서버가 만든 뮤텍스와 같은 조건: 접근 거부는 잠금 없음이 아니다
        use std::ffi::c_void;
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        #[repr(C)]
        struct SecurityAttributes {
            length: u32,
            descriptor: *mut c_void,
            inherit: i32,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateMutexW(security: *const c_void, owned: i32, name: *const u16) -> *mut c_void;
            fn LocalFree(memory: *mut c_void) -> *mut c_void;
        }
        #[link(name = "advapi32")]
        unsafe extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text: *const u16,
                revision: u32,
                descriptor: *mut *mut c_void,
                size: *mut u32,
            ) -> i32;
        }
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        let dir = make_temp_dir("rust-fs-mcp-lock-refused");
        let path = dir.join("a.txt");
        std::fs::write(&path, "x").unwrap();
        let target = Target::resolve(path);
        let hash = target
            .key
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
        let name = wide(&format!("Global\\rust-fs-mcp-write-{hash:016x}"));

        // 1. 빈 DACL 의 뮤텍스 (누구에게도 열리지 않음)
        let mut attributes = SecurityAttributes {
            length: size_of::<SecurityAttributes>() as u32,
            descriptor: std::ptr::null_mut(),
            inherit: 0,
        };
        // SAFETY: NUL 종료 문자열, 받은 서술자는 뮤텍스 생성 뒤 해제
        let holder = unsafe {
            assert_ne!(
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    wide("D:P").as_ptr(),
                    1,
                    &mut attributes.descriptor,
                    std::ptr::null_mut(),
                ),
                0
            );
            let raw = CreateMutexW((&raw const attributes).cast(), 0, name.as_ptr());
            LocalFree(attributes.descriptor);
            assert!(!raw.is_null());
            OwnedHandle::from_raw_handle(raw)
        };

        // 2. 기한까지 기다린 뒤 오류, 사라지면 바로 획득
        let error = lock_targets(&[&target], Duration::from_millis(200))
            .err()
            .expect("the write went on without the lock");
        assert!(error.contains("nothing was written"), "{error}");
        drop(holder);
        let lock = lock_targets(&[&target], Duration::from_secs(5)).unwrap();
        assert_eq!(lock.servers.len(), 1);
        drop(lock);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn every_tool_reports_a_file_another_server_holds() {
        // 기한(30초)이 끝나면 항목마다 오류. 빈 응답은 쓰인 것으로 읽힌다.
        use crate::tools::fs::{
            handle_edit_lines_by_number, handle_replace_pattern_in_files,
            handle_replace_text_block, handle_write_file,
        };
        use serde_json::json;
        let dir = make_temp_dir("rust-fs-mcp-lock-held");
        let path = dir.join("a.txt");
        std::fs::write(&path, "one\n").unwrap();
        let text = path.display().to_string();
        let deadline = Instant::now() + Duration::from_secs(5);
        let held = native::ServerLock::acquire(&Target::resolve(path.clone()), deadline, &[])
            .unwrap()
            .unwrap();
        thread::scope(|scope| {
            for tool in ["write", "edit", "edit-lines", "replace"] {
                let text = &text;
                scope.spawn(move || {
                    let result = match tool {
                        "write" => handle_write_file(&json!({ "items": [
                            { "path": text, "content": "two\n" }
                        ] })),
                        "edit" => handle_replace_text_block(&json!({ "items": [
                            { "file_path": text, "old_string": "one", "new_string": "two" }
                        ] })),
                        "edit-lines" => handle_edit_lines_by_number(&json!({ "items": [
                            { "file_path": text, "start_line": 1, "replacement": "two" }
                        ] })),
                        _ => handle_replace_pattern_in_files(&json!({ "items": [
                            { "file_path": text, "pattern": "one", "replacement": "two" }
                        ] })),
                    };
                    assert!(result.is_error, "{tool}: {result:?}");
                    let answer = format!("{result:?}");
                    assert!(answer.contains("nothing was written"), "{tool}: {answer}");
                });
            }
        });
        drop(held);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn every_distinct_target_is_locked_once() {
        let dir = make_temp_dir("rust-fs-mcp-lock-many");
        let targets = ["a.txt", "b.txt", "a.txt", "c.txt"].map(|name| {
            std::fs::write(dir.join(name), "x").unwrap();
            Target::resolve(dir.join(name))
        });
        let targets: Vec<&Target> = targets.iter().collect();
        let lock = lock_targets(&targets, Duration::from_secs(5)).unwrap();
        assert_eq!((lock.keys.len(), lock.servers.len()), (3, 3));
        for target in targets {
            assert!(lock_targets(&[target], Duration::ZERO).is_err());
        }
        drop(lock);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn a_long_stream_list_is_carried_over() {
        let dir = make_temp_dir("rust-fs-mcp-swap-streams");
        let staged = fs::File::create(dir.join("staged.tmp")).unwrap();
        for (name, count, swap) in [
            ("none.txt", 0, Swap::Rename),
            ("one.txt", 1, Swap::Copy),
            // 목록이 판독 버퍼(1 KiB)를 넘는 개수
            ("many.txt", 20, Swap::Copy),
        ] {
            let path = dir.join(name);
            std::fs::write(&path, "one\n").unwrap();
            let streams: Vec<String> = (0..count)
                .map(|index| format!("{}:{index:060}", path.display()))
                .collect();
            for stream in &streams {
                std::fs::write(stream, "meta").unwrap();
            }
            let file = fs::File::open(&path).unwrap();
            let metadata = file.metadata().unwrap();
            assert_eq!(swap_for(&path, (&file, &metadata), &staged, false), swap);
            drop(file);
            let edited = crate::tools::fs::handle_replace_text_block(
                &serde_json::json!({ "items": [
                { "file_path": path.display().to_string(), "old_string": "one", "new_string": "two" }
            ] }),
            );
            assert!(!edited.is_error, "{edited:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "two\n");
            for stream in &streams {
                assert_eq!(std::fs::read_to_string(stream).unwrap(), "meta");
            }
        }
        drop(staged);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

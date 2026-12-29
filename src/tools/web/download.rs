//! download.rs
//! tools::web::download
//!
//! download-url-to-file handler: sandboxed URL -> file streaming through a same-directory temp file.
//! Only a complete 2xx body is published; every other outcome leaves the destination untouched.
//!

use super::{fetch_options, opt_bool, opt_str, opt_u64};
use crate::core::batch::{DOWNLOAD_PLAN, create_batch_response, run_batch, run_batch_parallel};
use crate::core::cancel::current_cancel_flag;
use crate::core::config::{canonical_key, target_path};
use crate::core::response::RawResult;
use crate::core::web::{
    DEFAULT_TIMEOUT_MS, FetchMeta, FetchOptions, MAX_ALLOWED_BYTES, enter_redial_scope,
    http_fetch_to_writer, sanitize_detail,
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

// No default cap below the hard ceiling: an omitted maxBytes downloads up to MAX_ALLOWED_BYTES.
const DOWNLOAD_DEFAULT_MAX_BYTES: u64 = MAX_ALLOWED_BYTES;
// 임시 파일 이름의 앞부분과 확장자
const TEMP_NAME: (&str, &str) = (".download-", ".tmp");
// 목적지 확인·게시 직렬화
static PUBLISH_LOCK: Mutex<()> = Mutex::new(());
// 디렉터리와 이름 앞부분별 마지막 고아 임시 파일 정리 시각
type SweepKey = (PathBuf, &'static str);
static SWEPT_DIRS: Mutex<BTreeMap<SweepKey, Instant>> = Mutex::new(BTreeMap::new());
// 고아 판정 나이 겸 디렉터리별 정리 간격
pub(super) const ORPHAN_AGE: Duration = Duration::from_secs(600);

// 1. download-url-to-file (sandboxed URL -> file) -----------------------------
pub fn handle_download_url_to_file(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };
    let opts = fetch_options(args, DOWNLOAD_DEFAULT_MAX_BYTES);
    let allow_private = false;
    // 목적지 중복 배치 순차 실행
    let mut targets = HashSet::new();
    let distinct = items
        .iter()
        .all(|item| opt_str(item, "path").is_none_or(|path| targets.insert(canonical_key(path))));
    let results = if distinct {
        run_batch_parallel(items, DOWNLOAD_PLAN, move |item| {
            download_one(item, &opts, allow_private)
        })
    } else {
        run_batch(items, |item| download_one(item, &opts, allow_private))
    };
    create_batch_response("download-url-to-file", results, true)
}

fn download_one(item: &Value, base_opts: &FetchOptions, allow_private: bool) -> RawResult {
    let Some(url) = opt_str(item, "url") else {
        return RawResult::error("url must be a string");
    };
    let Some(path) = opt_str(item, "path") else {
        return RawResult::error("path must be a string");
    };
    let target = match target_path(path) {
        Ok(target) => target,
        Err(error) => {
            return RawResult::error(format!("{error}; nothing was written to {path}"));
        }
    };
    let overwrite = opt_bool(item, "overwrite", false);
    let mut opts = base_opts.clone();
    if let Some(value) = opt_u64(item, "maxBytes") {
        opts.max_bytes = value;
    }
    if let Some(value) = opt_u64(item, "timeoutMs") {
        opts.timeout_ms = value;
    }
    let _redial = enter_redial_scope(opts.timeout_ms > DEFAULT_TIMEOUT_MS);
    match fetch_to_target(url, &target, overwrite, &opts, allow_private) {
        Ok(meta) => RawResult::structured(
            format!(
                "Downloaded {} bytes from {} to {}",
                meta.bytes,
                meta.final_url,
                target.display()
            ),
            json!({
                "url": url,
                "finalUrl": meta.final_url,
                "path": target.display().to_string(),
                "bytes": meta.bytes,
                "status": meta.status,
                "contentType": meta.content_type
            }),
        ),
        Err(error) => RawResult::error(format!(
            "{error}; nothing was written to {}",
            target.display()
        )),
    }
}
// 본문 수신과 게시 (Err는 목적지 무변경)
fn fetch_to_target(
    url: &str,
    target: &Path,
    overwrite: bool,
    opts: &FetchOptions,
    allow_private: bool,
) -> Result<FetchMeta, String> {
    const TAKEN: &str = "File already exists (set overwrite:true)";
    if target.exists() && !overwrite {
        return Err(TAKEN.to_string());
    }
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create parent directory: {error}"))?;
    }
    // 전체 본문을 메모리에 버퍼링하지 않고 임시 파일로 스트림 후 rename(go 동일: 부분
    // 다운로드가 목적지 경로에 남지 않고, 대용량도 RSS를 부풀리지 않는다).
    let (temp, mut file) = create_download_temp(target)?;
    let meta = http_fetch_to_writer(url, opts, allow_private, &mut file)?;
    drop(file);
    if let Some(reason) = refusal(&meta) {
        return Err(reason);
    }

    // 원본 선삭제 없는 교체 게시
    let published = {
        let _publish_guard = PUBLISH_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        let cancelled = current_cancel_flag().is_some_and(|flag| flag.load(Ordering::Relaxed));
        if cancelled {
            return Err("Download cancelled by the client".to_string());
        }
        if !overwrite && target.exists() {
            Err(io::Error::from(io::ErrorKind::AlreadyExists))
        } else {
            fs::rename(&temp.path, target)
        }
    };
    match published {
        Ok(()) => Ok(meta),
        Err(error) if !overwrite && error.kind() == io::ErrorKind::AlreadyExists => {
            Err(TAKEN.to_string())
        }
        Err(error) if overwrite && target.exists() => {
            Err(format!("Failed to replace the file: {error}"))
        }
        Err(error) => Err(format!("Failed to write the file: {error}")),
    }
}

// 파일로 게시하지 않을 응답의 사유
fn refusal(meta: &FetchMeta) -> Option<String> {
    let origin = format!(
        "HTTP {} from {}",
        meta.status,
        sanitize_detail(&meta.final_url)
    );
    if let Some(label) = meta.challenge {
        return Some(format!("{origin} is a bot challenge page ({label})"));
    }
    if !(200..300).contains(&meta.status) {
        return Some(format!("{origin} is not a successful download"));
    }
    (meta.bytes == 0).then(|| format!("{origin} returned an empty body"))
}

// 2. Temp file ownership ------------------------------------------------------
// 모든 종료 경로에서 지워지는 임시 파일 (게시 뒤에는 경로가 비어 무동작)
struct DownloadTemp {
    path: PathBuf,
}
impl Drop for DownloadTemp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
// 목적지와 같은 디렉터리에 충돌 없는 임시 파일을 만든다(create_new로 경합 방지).
// 파일 잠금은 다른 서버의 고아 정리에 살아 있는 다운로드임을 알린다.
fn create_download_temp(target: &Path) -> Result<(DownloadTemp, File), String> {
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    sweep_orphans(dir, TEMP_NAME, Instant::now());
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    for attempt in 0u32..16 {
        let path = dir.join(format!(".download-{stamp}-{attempt}.tmp"));
        match File::create_new(&path) {
            Ok(file) => {
                let _ = file.try_lock();
                return Ok((DownloadTemp { path }, file));
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("Failed to create temp file: {error}")),
        }
    }
    Err("Failed to create temp file: exhausted candidates".to_string())
}
// 강제 종료된 서버가 남긴 임시 파일 정리 (디렉터리별 간격마다 1회)
// - 이름은 앞부분, 숫자와 하이픈, 확장자
pub(super) fn sweep_orphans(
    dir: &Path,
    (prefix, suffix): (&'static str, &'static str),
    now: Instant,
) {
    let mut swept = SWEPT_DIRS.lock().unwrap_or_else(PoisonError::into_inner);
    let key = (dir.to_path_buf(), prefix);
    let last_sweep = swept.get(&key);
    if last_sweep.is_some_and(|last| now.saturating_duration_since(*last) < ORPHAN_AGE) {
        return;
    }
    swept.insert(key, now);
    drop(swept);

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let ours = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(|name| name.strip_suffix(suffix))
            .is_some_and(|stamp| stamp.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
        if !ours {
            continue;
        }
        let modified = entry.metadata().and_then(|meta| meta.modified()).ok();
        let stale = modified
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > ORPHAN_AGE);
        // 여는 것만으로 쓰는 중인 쪽이 막힘
        if !stale {
            continue;
        }
        let path = entry.path();
        let abandoned = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .is_ok_and(|file| file.try_lock().is_ok());
        if abandoned {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::serve_loopback_http;

    fn make_download_dir(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join(format!("rust-fs-mcp-download-{label}-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }
    fn serve_text_body(body: &'static str) -> (String, std::thread::JoinHandle<usize>) {
        serve_loopback_http(0, move |_| {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        })
    }

    #[test]
    fn every_failure_says_nothing_was_written() {
        let dir = make_download_dir("nothing");
        fs::write(dir.join("taken.txt"), "old").unwrap();
        fs::create_dir_all(dir.join("folder/keep")).unwrap();
        let refused = |name: &str, extra: Value, response: Option<&'static str>| {
            let target = name
                .split('/')
                .fold(dir.clone(), |path, part| path.join(part));
            let served = response.map(|text| serve_loopback_http(0, move |_| text.to_string()));
            let url = served
                .as_ref()
                .map_or("http://127.0.0.1:9/", |(url, _)| url.as_str());
            let mut item = json!({ "url": url, "path": target.display().to_string() });
            item.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let answer =
                handle_download_url_to_file(&json!({ "items": [item], "timeoutMs": 3000 }));
            if let Some((_, server)) = served {
                server.join().unwrap();
            }
            assert!(answer.is_error, "{name}: {answer:?}");
            let text = answer.content[0]["text"].as_str().unwrap();
            let ending = format!("; nothing was written to {}", target.display());
            assert!(text.trim_end().ends_with(&ending), "{name}: {text}");
            assert_eq!(text.matches("nothing was written").count(), 1, "{text}");
            text.to_string()
        };
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnine byte";
        let short = "HTTP/1.1 200 OK\r\nContent-Length: 99\r\nConnection: close\r\n\r\nshort";
        let missing = "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\nno";
        refused("big.bin", json!({ "maxBytes": 3 }), Some(ok));
        refused("short.bin", json!({}), Some(short));
        refused("gone.bin", json!({}), Some(missing));
        refused("dead.bin", json!({}), None);
        let taken = refused("taken.txt", json!({}), None);
        assert!(taken.contains("File already exists"), "{taken}");
        let below = refused("taken.txt/below.bin", json!({}), None);
        assert!(below.contains("parent directory"), "{below}");
        let folder = refused("folder", json!({ "overwrite": true }), Some(ok));
        assert!(folder.contains("Failed to replace the file"), "{folder}");
        // 임시 파일·부분 본문 잔여 없음
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        assert_eq!(fs::read_to_string(dir.join("taken.txt")).unwrap(), "old");
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn download_requires_url_and_path() {
        let result =
            handle_download_url_to_file(&json!({ "items": [{ "url": "https://example.com/" }] }));
        assert!(result.is_error);
    }
    #[test]
    fn overwrite_replaces_existing_file() {
        let dir = make_download_dir("overwrite");
        let target = dir.join("data.txt");
        fs::write(&target, "old").unwrap();
        let (url, server) = serve_text_body("new body");
        let result = handle_download_url_to_file(&json!({
            "items": [{ "url": url, "path": target.display().to_string(), "overwrite": true }]
        }));
        server.join().unwrap();
        assert!(!result.is_error, "{result:?}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "new body");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn failed_publish_keeps_directory_target() {
        let dir = make_download_dir("blocked");
        let target = dir.join("occupied");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("keep.txt"), "keep").unwrap();
        let (url, server) = serve_text_body("new body");
        let result = handle_download_url_to_file(&json!({
            "items": [{ "url": url, "path": target.display().to_string(), "overwrite": true }]
        }));
        server.join().unwrap();
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("Failed to replace"), "{text}");
        assert_eq!(fs::read_to_string(target.join("keep.txt")).unwrap(), "keep");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn failed_rename_keeps_locked_original() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = make_download_dir("locked");
        let target = dir.join("data.txt");
        fs::write(&target, "old").unwrap();
        // 공유 없는 핸들 (교체 차단)
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        let (url, server) = serve_text_body("new body");
        let result = handle_download_url_to_file(&json!({
            "items": [{ "url": url, "path": target.display().to_string(), "overwrite": true }]
        }));
        server.join().unwrap();
        drop(locked);
        assert!(result.is_error, "{result:?}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn duplicate_destination_fails_second_item() {
        let dir = make_download_dir("duplicate");
        let target = dir.join("data.txt").display().to_string();
        let (first_url, first_server) = serve_text_body("first");
        let (second_url, second_server) = serve_text_body("second");
        let result = handle_download_url_to_file(&json!({
            "items": [
                { "url": first_url, "path": target },
                { "url": second_url, "path": target }
            ]
        }));
        first_server.join().unwrap();
        // 미요청 서버 해제 연결
        let second_addr = second_url
            .trim_start_matches("http://")
            .trim_end_matches('/');
        let _ = std::net::TcpStream::connect(second_addr);
        second_server.join().unwrap();
        let outcomes = &result.structured.as_ref().unwrap()["results"];
        assert_eq!(outcomes[0]["ok"], true, "{result:?}");
        assert_eq!(outcomes[1]["ok"], false, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("File already exists"), "{text}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "first");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn late_destination_is_not_replaced() {
        let dir = make_download_dir("late");
        let target = dir.join("data.txt");
        let late_target = target.clone();
        // 응답 직전 목적지 선점
        let (url, server) = serve_loopback_http(0, move |_| {
            fs::write(&late_target, "external").unwrap();
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nnew".to_string()
        });
        let result = handle_download_url_to_file(&json!({
            "items": [{ "url": url, "path": target.display().to_string() }]
        }));
        server.join().unwrap();
        assert!(result.is_error, "{result:?}");
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("File already exists"), "{text}");
        assert_eq!(fs::read_to_string(&target).unwrap(), "external");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn orphans_are_swept_again_after_the_interval() {
        let dir = make_download_dir("orphans");
        let leave_orphan = |stamp: u32| {
            let path = dir.join(format!(".download-{stamp}-0.tmp"));
            let file = File::create_new(&path).unwrap();
            let long_ago = std::time::SystemTime::now() - ORPHAN_AGE * 2;
            file.set_modified(long_ago).unwrap();
            path
        };
        let start = Instant::now();
        let first = leave_orphan(1);
        sweep_orphans(&dir, TEMP_NAME, start);
        assert!(!first.exists());

        // 간격 안의 다운로드는 훑지 않음
        let second = leave_orphan(2);
        sweep_orphans(&dir, TEMP_NAME, start + ORPHAN_AGE / 2);
        assert!(second.exists());

        // 간격 뒤 정리, 새 파일과 잠긴 파일은 유지
        let fresh = dir.join(".download-3-0.tmp");
        fs::write(&fresh, "live").unwrap();
        let locked = leave_orphan(4);
        let live = File::open(&locked).unwrap();
        live.try_lock().unwrap();
        sweep_orphans(&dir, TEMP_NAME, start + ORPHAN_AGE);
        assert!(!second.exists());
        assert!(fresh.exists() && locked.exists());
        drop(live);
        fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn sweep_never_locks_a_fresh_file() {
        let dir = make_download_dir("fresh");
        let mut live = File::create_new(dir.join(".download-5-0.tmp")).unwrap();
        let (folder, start) = (dir.clone(), Instant::now());
        let sweeper = std::thread::spawn(move || {
            for turn in 1..=2_000 {
                sweep_orphans(&folder, TEMP_NAME, start + ORPHAN_AGE * turn);
            }
        });
        while !sweeper.is_finished() {
            io::Write::write_all(&mut live, b"live").unwrap();
        }
        sweeper.join().unwrap();
        drop(live);
        fs::remove_dir_all(&dir).unwrap();
    }
}

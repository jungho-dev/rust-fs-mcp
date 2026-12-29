//! path_ops.rs
//! tools::fs::path_ops
//!
//! copy-path / move-path / delete-path-permanently / get-path-info handlers.
//! move-path never replaces a destination without force, and across volumes it stages a full copy before the source goes.
//! Links are handled as links: removing one keeps its target, and a skipped or refused link is always named.
//! Shares and FAT volumes refuse to delete read-only entries, so a refusal is retried with read-only lifted.
//!

use super::shared::{ensure_parent_dir, path_touched, transfer_touched};
use crate::core::batch::{
    STAT_PLAN, create_batch_response, run_batch_mutation, run_batch_parallel,
};
use crate::core::config::{describe_nearby, ensure_path_allowed, target_path};
use crate::core::encoding::{
    NulText, SNIFF_BYTES, decode_bytes, has_utf16_bom, looks_utf16_prefix, sniff_nul_text,
};
use crate::core::response::RawResult;
use crate::core::sql::Sha256;
use crate::tools::args::common::{bool_field, readable_path};
use crate::tools::search::find::format_rfc3339_local;
use serde_json::{Value, json};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

// 0-1. Content scan -----------------------------------------------------------
// get-path-info lines/hash: 64 KiB 청크 한 번 스트리밍
const SCAN_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy)]
struct ContentProbe {
    lines: bool,
    hash: bool,
}
struct TextStats {
    line_count: u64,
    crlf_lines: u64,
    lf_lines: u64,
    final_newline: bool,
    encoding: &'static str,
    lossy: bool,
}
struct ContentStats {
    sha256: Option<String>,
    text: Option<TextStats>,
}
// 줄바꿈 계수기: 바이트 단위(UTF-8, EUC-KR) 또는 UTF-16 코드 단위, 청크 경계의 \r|\n 과 홀수 바이트 이어 받기
#[derive(Default)]
struct NewlineCounter {
    started: bool,
    utf16: Option<bool>,
    pending: Option<u8>,
    last: Option<u16>,
    newlines: u64,
    crlf: u64,
}
impl NewlineCounter {
    fn feed(&mut self, chunk: &[u8]) {
        // 1. 첫 청크에서 BOM 판정 후 건너뜀
        let mut chunk = chunk;
        let first_chunk = !self.started;
        self.started = true;
        if first_chunk && has_utf16_bom(chunk) {
            self.utf16 = Some(chunk[0] == 0xFE);
            chunk = &chunk[2..];
        } else if first_chunk && chunk.starts_with(&[0xEF, 0xBB, 0xBF]) {
            chunk = &chunk[3..];
        } else if first_chunk && looks_utf16_prefix(chunk) {
            // BOM 없는 UTF-16: 스니프한 바이트 순서
            self.utf16 = Some(decode_bytes(chunk.to_vec()).encoding.name() == "UTF-16BE");
        }
        let Some(big_endian) = self.utf16 else {
            // 2. 바이트 단위
            for index in memchr::memchr_iter(b'\n', chunk) {
                self.newlines += 1;
                let previous = index
                    .checked_sub(1)
                    .map_or(self.last, |at| Some(u16::from(chunk[at])));
                self.crlf += u64::from(previous == Some(u16::from(b'\r')));
            }
            if let Some(&byte) = chunk.last() {
                self.last = Some(u16::from(byte));
            }
            return;
        };
        // 3. UTF-16 코드 단위
        let mut bytes = chunk.iter().copied();
        while let Some(first) = self.pending.take().or_else(|| bytes.next()) {
            let Some(second) = bytes.next() else {
                self.pending = Some(first);
                break;
            };
            let unit = if big_endian {
                u16::from_be_bytes([first, second])
            } else {
                u16::from_le_bytes([first, second])
            };
            if unit == u16::from(b'\n') {
                self.newlines += 1;
                self.crlf += u64::from(self.last == Some(u16::from(b'\r')));
            }
            self.last = Some(unit);
        }
    }
}

// 0-2. Tree listing -----------------------------------------------------------
// 경로가 없다는 뜻의 오류 종류
const ABSENT_KINDS: [std::io::ErrorKind; 3] = [
    std::io::ErrorKind::NotFound,
    std::io::ErrorKind::NotADirectory,
    std::io::ErrorKind::InvalidFilename,
];
const NAMED_LINKS_MAX: usize = 20;
const DESTINATION_EXISTS: &str = "destination exists; set force: true to replace it";

// 복사 전 트리 목록 (루트 기준 상대 경로, 링크는 따라가지 않음)
#[derive(Default, PartialEq)]
struct TreeListing {
    dirs: Vec<PathBuf>,
    files: Vec<(PathBuf, u64, Option<SystemTime>)>,
    links: Vec<PathBuf>,
}

// 1. Path tools ---------------------------------------------------------------
pub fn handle_copy_path(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let results = run_batch_mutation(items, transfer_touched, copy_item);
    create_batch_response("copy-path", results, false)
}
pub fn handle_move_path(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let results = run_batch_mutation(items, transfer_touched, move_item);
    create_batch_response("move-path", results, false)
}
pub fn handle_delete_path_permanently(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };

    let results = run_batch_mutation(items, path_touched, remove_item);
    create_batch_response("delete-path-permanently", results, false)
}
pub fn handle_get_path_info(args: &Value) -> RawResult {
    let allow_missing = bool_field(args, "allowMissing", false);
    let Some(paths) = args.get("paths").and_then(Value::as_array) else {
        return RawResult::error("paths must be an array (e.g. paths:[\"C:/absolute/path\"])");
    };
    let hash = match args.get("hash") {
        None | Some(Value::Null) => false,
        Some(Value::String(name)) if name == "sha256" => true,
        Some(_) => return RawResult::error("hash must be \"sha256\""),
    };
    let probe = ContentProbe {
        lines: bool_field(args, "lines", false),
        hash,
    };

    let items = paths
        .iter()
        .filter_map(Value::as_str)
        .map(|path| json!({ "path": path }))
        .collect::<Vec<_>>();
    let results = run_batch_parallel(&items, STAT_PLAN, move |item| {
        info_item(item, allow_missing, probe)
    });
    create_batch_response("get-path-info", results, false)
}
fn copy_item(item: &Value) -> RawResult {
    let Some(source) = item.get("source").and_then(Value::as_str) else {
        return RawResult::error("source must be a string");
    };
    let Some(destination) = item.get("destination").and_then(Value::as_str) else {
        return RawResult::error("destination must be a string");
    };

    let source = match readable_path(source) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let from = literal_path(&source);
    let source_meta = match fs::metadata(&from) {
        Ok(metadata) => metadata,
        Err(error) => return RawResult::error(describe_unreachable(&source, &error)),
    };
    let destination = match target_path(destination) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let to = literal_path(&destination);
    let recursive = bool_field(item, "recursive", false);
    let force = bool_field(item, "force", false);
    let occupied = fs::symlink_metadata(&to).is_ok();
    if occupied && !force {
        return RawResult::error(format!("Destination exists: {}", destination.display()));
    }
    if source_meta.is_dir() && !recursive {
        return RawResult::error("recursive must be true to copy a directory");
    }
    // 자기 자신·하위 복사 차단
    let source_root = fs::canonicalize(&from).unwrap_or_else(|_| from.clone());
    let nests_in_source = (source_meta.is_dir() || occupied)
        && to
            .ancestors()
            .find_map(|ancestor| fs::canonicalize(ancestor).ok())
            .is_some_and(|existing| existing.starts_with(&source_root));
    if nests_in_source {
        return RawResult::error(format!(
            "Cannot copy a path into itself: {} -> {}",
            source.display(),
            destination.display()
        ));
    }
    if let Err(error) = ensure_parent_dir(&destination) {
        return RawResult::error(error);
    }

    let result = list_tree(&source_root)
        .and_then(|listing| copy_tree(&source_root, &to, &listing).map(|()| listing.links));
    match result {
        Ok(links) => {
            let mut text = format!("Copied {} -> {}", source.display(), destination.display());
            let mut structured = json!({
                "source": source.display().to_string(),
                "destination": destination.display().to_string()
            });
            // 복사하지 않은 링크
            if !links.is_empty() {
                text.push_str(&format!("; links not copied: {}", name_links(&links)));
                structured["skippedLinks"] = json!(links.len());
            }
            RawResult::structured(text, structured)
        }
        Err(error) => RawResult::error(format!("Failed to copy: {error}")),
    }
}
fn move_item(item: &Value) -> RawResult {
    let Some(source) = item.get("source").and_then(Value::as_str) else {
        return RawResult::error("source must be a string");
    };
    let Some(destination) = item.get("destination").and_then(Value::as_str) else {
        return RawResult::error("destination must be a string");
    };

    let source = match ensure_path_allowed(source) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let from = literal_path(&source);
    if let Err(error) = fs::symlink_metadata(&from) {
        return RawResult::error(describe_unreachable(&source, &error));
    }
    let destination = match target_path(destination) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    if let Err(error) = ensure_parent_dir(&destination) {
        return RawResult::error(error);
    }
    let to = literal_path(&destination);
    let force = bool_field(item, "force", false);
    let moved = match rename_without_replace(&from, &to) {
        Ok(()) => Ok(()),
        // rename cannot cross volumes (C: -> D: fails with NOT_SAME_DEVICE / EXDEV),
        // so fall back to copy + remove-source for cross-device moves.
        Err(error) if is_cross_device(&error) => copy_then_remove(&from, &to, force),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && force => {
            fs::rename(&from, &to).map_err(|error| error.to_string())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(DESTINATION_EXISTS.to_string())
        }
        Err(error) => Err(error.to_string()),
    };
    match moved {
        Ok(()) => RawResult::structured(
            format!("Moved {} -> {}", source.display(), destination.display()),
            json!({
                "source": source.display().to_string(),
                "destination": destination.display().to_string()
            }),
        ),
        Err(error) => RawResult::error(format!(
            "Failed to move {} -> {}: {error}",
            source.display(),
            destination.display()
        )),
    }
}
fn remove_item(item: &Value) -> RawResult {
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };

    let path = match ensure_path_allowed(path) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let force = bool_field(item, "force", false);
    let target = literal_path(&path);
    let file_type = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if force && ABSENT_KINDS.contains(&error.kind()) => {
            return RawResult::structured(
                format!("Already absent: {}", path.display()),
                json!({ "path": path.display().to_string(), "removed": false }),
            );
        }
        Err(error) => return RawResult::error(describe_unreachable(&path, &error)),
    };
    // 폴더 링크는 링크만 제거 (대상 유지)
    #[cfg(windows)]
    let is_dir_link = std::os::windows::fs::FileTypeExt::is_symlink_dir(&file_type);
    #[cfg(not(windows))]
    let is_dir_link = false;
    if file_type.is_dir() && !bool_field(item, "recursive", false) {
        return RawResult::error("recursive must be true to remove a directory");
    }
    let before = file_type.is_dir().then(|| list_tree(&target));
    let result = if file_type.is_dir() {
        fs::remove_dir_all(&target)
    } else if is_dir_link {
        fs::remove_dir(&target)
    } else {
        fs::remove_file(&target)
    };
    // 공유와 FAT 계열의 읽기 전용 거부
    let result = match result {
        Err(error) if cfg!(windows) && error.kind() == std::io::ErrorKind::PermissionDenied => {
            list_tree(&target).and_then(|listing| remove_listed(&target, &listing))
        }
        result => result.map_err(|error| error.to_string()),
    };

    match result {
        Ok(()) => RawResult::structured(
            format!("Removed {}", path.display()),
            json!({ "path": path.display().to_string(), "removed": true }),
        ),
        Err(error) => {
            let removed = before.map(|before| describe_removed(&target, before));
            RawResult::error(format!(
                "Failed to remove {}: {error}{}",
                path.display(),
                removed.unwrap_or_default()
            ))
        }
    }
}
// 멈춘 폴더 제거가 이미 지운 항목 수 (없으면 빈 문구)
fn describe_removed(root: &Path, before: Result<TreeListing, String>) -> String {
    let Ok(before) = before else {
        return "; part of the tree may already be removed".to_string();
    };
    let files = before.files.iter().map(|(relative, _, _)| relative);
    let entries = files.chain(&before.links).chain(&before.dirs);
    let total = before.files.len() + before.links.len() + before.dirs.len();
    let removed = entries
        .filter(|relative| {
            fs::symlink_metadata(root.join(relative))
                .is_err_and(|error| ABSENT_KINDS.contains(&error.kind()))
        })
        .count();
    if removed == 0 {
        return String::new();
    }
    format!(
        "; {removed} of {total} entries were removed, {} are left",
        total - removed
    )
}
fn info_item(item: &Value, allow_missing: bool, probe: ContentProbe) -> RawResult {
    let Some(given) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };
    let path = match readable_path(given) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };

    // 찾은 항목은 받은 표기 그대로 (없는 경로만 해석한 절대 경로)
    let target = literal_path(&path);
    let own_metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(error) if allow_missing && ABSENT_KINDS.contains(&error.kind()) => {
            return RawResult::structured(
                format!("Missing path: {}", path.display()),
                json!({ "path": path.display().to_string(), "missing": true }),
            );
        }
        Err(error) => return RawResult::error(describe_unreachable(&path, &error)),
    };
    let followed = if own_metadata.is_symlink() {
        fs::metadata(&target)
    } else {
        Ok(own_metadata)
    };
    let metadata = match followed {
        Ok(metadata) => metadata,
        // 대상에 닿지 않는 링크
        Err(error) => {
            let link_target = fs::read_link(&target)
                .map(|link| link.display().to_string())
                .unwrap_or_default();
            return RawResult::structured(
                format!("{given}: link to {link_target}, target unreachable: {error}"),
                json!({ "path": given }),
            );
        }
    };

    let kind = if metadata.is_dir() {
        "directory".to_string()
    } else {
        format!("{} bytes", metadata.len())
    };
    let mut text = format!("{given}: {kind}");
    if let Ok(modified) = metadata.modified() {
        text.push_str(" modified=");
        text.push_str(&format_rfc3339_local(modified));
    }
    // 본문에 실은 값(종류, 수정 시각)은 구조화 필드에서 제외
    let mut structured = json!({
        "path": given,
        "isFile": metadata.is_file(),
        "len": metadata.len(),
        "readonly": metadata.permissions().readonly(),
        "created": timestamp(metadata.created().ok()),
        "accessed": timestamp(metadata.accessed().ok())
    });
    if !metadata.is_file() || !(probe.lines || probe.hash) {
        return RawResult::structured(text, structured);
    }

    // 내용 통계 (일반 파일만)
    let stats = match scan_content(&target, probe) {
        Ok(stats) => stats,
        Err((step, error)) => {
            return RawResult::error(format!("Failed to {step} {}: {error}", target.display()));
        }
    };
    match (&stats.text, probe.lines) {
        (Some(lines), true) => {
            text.push_str(&format!(
                " lines={} crlf={} lf={} finalNewline={} encoding={}",
                lines.line_count,
                lines.crlf_lines,
                lines.lf_lines,
                lines.final_newline,
                lines.encoding
            ));
            structured["lineCount"] = json!(lines.line_count);
            structured["crlfLines"] = json!(lines.crlf_lines);
            structured["lfLines"] = json!(lines.lf_lines);
            structured["finalNewline"] = json!(lines.final_newline);
            structured["encoding"] = json!(lines.encoding);
            if lines.lossy {
                structured["lossy"] = json!(true);
            }
        }
        (None, true) => {
            text.push_str(" binary=true");
            structured["binary"] = json!(true);
        }
        (_, false) => {}
    }
    if let Some(sha256) = stats.sha256 {
        text.push_str(&format!(" sha256={sha256}"));
        structured["sha256"] = json!(sha256);
    }
    RawResult::structured(text, structured)
}
// find-paths-by-attributes lines: 텍스트 파일 줄 수 (바이너리는 None)
pub(crate) fn text_line_count(path: &Path) -> std::io::Result<Option<u64>> {
    let probe = ContentProbe {
        lines: true,
        hash: false,
    };
    match scan_content(path, probe) {
        Ok(stats) => Ok(stats.text.map(|text| text.line_count)),
        Err((_, error)) => Err(error),
    }
}
// get-path-info 내용 스트리밍: 해시와 줄 통계를 한 번에 계산 (오류는 실패한 단계와 함께)
fn scan_content(
    path: &Path,
    probe: ContentProbe,
) -> Result<ContentStats, (&'static str, std::io::Error)> {
    // 1. 청크 스트리밍
    let mut file = fs::File::open(path).map_err(|error| ("open", error))?;
    let mut buffer = vec![0u8; SCAN_CHUNK_BYTES];
    let mut hasher = probe.hash.then(Sha256::new);
    let mut counter = NewlineCounter::default();
    let mut sample: Vec<u8> = Vec::new();
    let mut sample_truncated = false;
    loop {
        let read = file.read(&mut buffer).map_err(|error| ("read", error))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        if let Some(hasher) = hasher.as_mut() {
            hasher.update(chunk);
        }
        if probe.lines {
            counter.feed(chunk);
        }
        let room = SCAN_CHUNK_BYTES - sample.len();
        sample_truncated |= read > room;
        sample.extend_from_slice(&chunk[..read.min(room)]);
    }
    let sha256 = hasher.map(|hasher| {
        hasher
            .finish()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    });

    // 2. 바이너리 판정과 인코딩 표본
    let probe_end = sample.len().min(SNIFF_BYTES);
    let holds_nul = probe.lines && memchr::memchr(0, &sample[..probe_end]).is_some();
    let is_binary = holds_nul
        && !looks_utf16_prefix(&sample)
        && !matches!(
            sniff_nul_text(&mut sample.as_slice(), true),
            Ok(Some(NulText::Gaps))
        );
    if !probe.lines || is_binary {
        return Ok(ContentStats { sha256, text: None });
    }
    // 잘린 표본 끝의 미완성 문자는 판정에서 뚝다
    // UTF-16: 홀수 바이트와 상위 서로게이트, UTF-8: 미완성 연속, EUC-KR: 짝 없는 앞 바이트
    let even = sample.len() & !1;
    let high_surrogate = counter
        .utf16
        .zip(even.checked_sub(2).map(|at| [sample[at], sample[at + 1]]))
        .is_some_and(|(big_endian, pair)| {
            let unit = if big_endian {
                u16::from_be_bytes(pair)
            } else {
                u16::from_le_bytes(pair)
            };
            (0xD800..0xDC00).contains(&unit)
        });
    let utf8 =
        std::str::from_utf8(&sample).map_err(|error| (error.valid_up_to(), error.error_len()));
    let high_tail = sample
        .iter()
        .rev()
        .take_while(|byte| **byte >= 0x80)
        .count();
    let keep = match (sample_truncated, counter.utf16, utf8) {
        (false, _, _) | (true, None, Ok(_)) => sample.len(),
        (true, Some(_), _) => even - if high_surrogate { 2 } else { 0 },
        (true, None, Err((valid_up_to, None))) => valid_up_to,
        (true, None, Err((_, Some(_)))) => sample.len() - high_tail % 2,
    };
    sample.truncate(keep);
    let decoded = decode_bytes(sample);

    // 3. 줄 통계
    let final_newline = counter.last == Some(u16::from(b'\n'));
    let open_tail = u64::from(counter.last.is_some() && !final_newline);
    Ok(ContentStats {
        sha256,
        text: Some(TextStats {
            line_count: counter.newlines + open_tail,
            crlf_lines: counter.crlf,
            lf_lines: counter.newlines - counter.crlf,
            final_newline,
            encoding: decoded.encoding.name(),
            lossy: decoded.lossy,
        }),
    })
}
// 2. Copy and cross-device helpers --------------------------------------------
// Windows ERROR_NOT_SAME_DEVICE(17) / POSIX EXDEV(18): rename refused across volumes.
fn is_cross_device(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::CrossesDevices {
        return true;
    }
    match error.raw_os_error() {
        Some(17) => cfg!(windows),
        Some(18) => !cfg!(windows),
        _ => false,
    }
}
fn copy_then_remove(source: &Path, destination: &Path, force: bool) -> Result<(), String> {
    // 1. 옮길 수 없는 경우 거부
    let occupied = fs::symlink_metadata(destination).is_ok();
    if occupied && !force {
        return Err(DESTINATION_EXISTS.to_string());
    }
    let listing = list_tree(source)?;
    if !listing.links.is_empty() {
        return Err(format!(
            "nothing was moved, links cannot cross volumes: {}; remove them or move their parts separately",
            name_links(&listing.links)
        ));
    }

    // 2. 대상 옆 임시 이름으로 복사
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_nanos())
        .unwrap_or(0);
    let stage_name = format!(".rust-fs-mcp-move-{}-{stamp}.tmp", std::process::id());
    let stage = destination.with_file_name(&stage_name);
    let committed = copy_tree(source, &stage, &listing).and_then(|()| {
        // 복사 중 바뀐 원본, 원본 안쪽 대상
        if list_tree(source)? != listing {
            return Err(
                "the source changed during the copy, or the destination is inside it".to_string(),
            );
        }
        // 다른 표기의 같은 폴더 (원본을 덮어쓴 뒤 지우는 경우)
        if occupied && fs::symlink_metadata(source.with_file_name(&stage_name)).is_ok() {
            return Err(
                "both paths name the same folder; write them with the same prefix".to_string(),
            );
        }
        let renamed = if force {
            fs::rename(&stage, destination)
        } else {
            rename_without_replace(&stage, destination)
        };
        renamed.map_err(|error| error.to_string())
    });
    if let Err(error) = committed {
        // 만들다 만 사본에 실제로 있는 항목
        let cleaned = match fs::symlink_metadata(&stage) {
            Ok(_) => list_tree(&stage).and_then(|staged| remove_listed(&stage, &staged)),
            Err(_) => Ok(()),
        };
        let leftover = cleaned
            .err()
            .map(|left| format!("; its partial copy could not be removed: {left}"))
            .unwrap_or_default();
        return Err(format!("nothing was moved: {error}{leftover}"));
    }

    // 3. 원본 제거
    remove_listed(source, &listing).map_err(|error| {
        format!("copied in full, but the source could not be removed completely: {error}")
    })
}
// 목록에 있는 항목만 제거 (목록 뒤 생긴 파일은 유지, 링크는 링크만)
fn remove_listed(root: &Path, listing: &TreeListing) -> Result<(), String> {
    let files = listing.files.iter().map(|(relative, _, _)| relative);
    // 하위 폴더 먼저
    for relative in files.chain(&listing.links).chain(listing.dirs.iter().rev()) {
        // 루트가 파일이면 이어 붙이지 않음
        let path = if relative.as_os_str().is_empty() {
            root.to_path_buf()
        } else {
            root.join(relative)
        };
        // 폴더 링크도 폴더 제거 호출
        #[cfg(windows)]
        let is_dir_link = fs::symlink_metadata(&path).is_ok_and(|metadata| {
            std::os::windows::fs::FileTypeExt::is_symlink_dir(&metadata.file_type())
        });
        #[cfg(not(windows))]
        let is_dir_link = false;
        let is_dir = is_dir_link || listing.dirs.binary_search(relative).is_ok();
        let removed = if is_dir {
            fs::remove_dir(&path)
        } else {
            fs::remove_file(&path)
        };
        // 공유와 FAT 계열의 읽기 전용 거부
        #[cfg(windows)]
        let removed = match removed {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                remove_read_only(&path, is_dir, error)
            }
            removed => removed,
        };
        match removed {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                // 루트 이름은 호출자의 문구에 있음
                if relative.as_os_str().is_empty() {
                    return Err(error.to_string());
                }
                return Err(format!("{}: {error}", path.display()));
            }
            _ => {}
        }
    }
    Ok(())
}
// 읽기 전용을 잠시 풀고 제거 (실패한 항목과 같은 파일의 다른 이름은 읽기 전용 복원)
#[cfg(windows)]
fn remove_read_only(path: &Path, is_dir: bool, refusal: std::io::Error) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_ATTRIBUTE_READONLY: u32 = 0x1;
    const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }

    let metadata = fs::symlink_metadata(path)?;
    if !metadata.permissions().readonly() {
        return Err(refusal);
    }

    // 1. 이름이 사라진 뒤에도 쓰는 복원용 핸들
    let handle = fs::OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;

    // 2. 해제
    let writable = match metadata.file_attributes() & !FILE_ATTRIBUTE_READONLY {
        0 => FILE_ATTRIBUTE_NORMAL,
        attributes => attributes,
    };
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: NUL 로 끝나는 버퍼는 호출 동안 유효
    if unsafe { SetFileAttributesW(wide.as_ptr(), writable) } == 0 {
        return Err(std::io::Error::last_os_error());
    }

    // 3. 제거와 복원
    let removed = if is_dir {
        fs::remove_dir(path)
    } else {
        fs::remove_file(path)
    };
    let restored = handle.set_permissions(metadata.permissions());
    removed.and(restored)
}
// 기존 대상을 덮지 않는 이름 변경 (대소문자만 바꾸는 변경은 허용)
#[cfg(windows)]
fn rename_without_replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(from: *const u16, to: *const u16, flags: u32) -> i32;
    }
    let [from, to] = [source, destination].map(|path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<u16>>()
    });
    // SAFETY: NUL 로 끝나는 두 버퍼는 호출 동안 유효
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}
#[cfg(not(windows))]
fn rename_without_replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    if fs::symlink_metadata(destination).is_err() {
        return fs::rename(source, destination);
    }
    // 대소문자 무시 볼륨에서 같은 항목이면 접은 이름이 하나뿐
    let [from, to] = [source, destination].map(|path| {
        (
            path.parent()
                .and_then(|parent| fs::canonicalize(parent).ok()),
            path.file_name()
                .map(|name| name.to_string_lossy().to_lowercase()),
        )
    });
    let twins = match &to.0 {
        Some(parent) if from == to => fs::read_dir(parent)?
            .flatten()
            .filter(|entry| Some(entry.file_name().to_string_lossy().to_lowercase()) == to.1)
            .count(),
        _ => 0,
    };
    if twins != 1 {
        return Err(std::io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(source, destination)
}
// 트리 목록 (디렉터리는 부모 먼저, 루트의 상대 경로는 빈 값)
fn list_tree(root: &Path) -> Result<TreeListing, String> {
    let mut listing = TreeListing::default();
    let root_metadata = fs::symlink_metadata(root).map_err(|error| error.to_string())?;
    let mut pending = vec![(PathBuf::new(), root_metadata)];
    while let Some((relative, metadata)) = pending.pop() {
        if metadata.is_symlink() {
            listing.links.push(relative);
            continue;
        }
        if !metadata.is_dir() {
            let modified = metadata.modified().ok();
            listing.files.push((relative, metadata.len(), modified));
            continue;
        }
        let folder = root.join(&relative);
        let entries =
            fs::read_dir(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        for entry in entries {
            let entry = entry.map_err(|error| format!("{}: {error}", folder.display()))?;
            let child = relative.join(entry.file_name());
            let metadata = entry
                .metadata()
                .map_err(|error| format!("{}: {error}", child.display()))?;
            pending.push((child, metadata));
        }
        listing.dirs.push(relative);
    }
    listing.dirs.sort();
    listing.files.sort();
    listing.links.sort();
    Ok(listing)
}
// 목록에 있는 디렉터리와 파일만 복사
fn copy_tree(source: &Path, destination: &Path, listing: &TreeListing) -> Result<(), String> {
    for relative in &listing.dirs {
        let folder = destination.join(relative);
        fs::create_dir_all(&folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    }
    for (relative, _, _) in &listing.files {
        // 루트가 파일이면 이어 붙이지 않음
        let [from, to] = [source, destination].map(|root| {
            if relative.as_os_str().is_empty() {
                root.to_path_buf()
            } else {
                root.join(relative)
            }
        });
        fs::copy(&from, &to).map_err(|error| format!("{}: {error}", from.display()))?;
    }
    // 읽기 전용 폴더 (Windows 는 폴더 안 쓰기를 막지 않음)
    #[cfg(windows)]
    for relative in &listing.dirs {
        let [from, to] = [source, destination].map(|root| root.join(relative));
        let permissions = fs::metadata(&from)
            .map_err(|error| format!("{}: {error}", from.display()))?
            .permissions();
        if permissions.readonly() {
            fs::set_permissions(&to, permissions)
                .map_err(|error| format!("{}: {error}", to.display()))?;
        }
    }
    Ok(())
}
// 링크 이름 나열 (상한 초과분은 개수)
fn name_links(links: &[PathBuf]) -> String {
    let mut names = links
        .iter()
        .take(NAMED_LINKS_MAX)
        .map(|link| {
            if link.as_os_str().is_empty() {
                "the path itself".to_string()
            } else {
                link.display().to_string()
            }
        })
        .collect::<Vec<_>>();
    if links.len() > NAMED_LINKS_MAX {
        names.push(format!("and {} more", links.len() - NAMED_LINKS_MAX));
    }
    names.join(", ")
}
// 없는 경로, 끊긴 링크, 그 밖의 접근 오류 구분
fn describe_unreachable(path: &Path, error: &std::io::Error) -> String {
    if !ABSENT_KINDS.contains(&error.kind()) {
        return format!("Cannot access {}: {error}", path.display());
    }
    if fs::symlink_metadata(literal_path(path)).is_ok() {
        return format!("Link target does not exist: {}", path.display());
    }
    format!(
        "Path does not exist: {}{}",
        path.display(),
        describe_nearby(path)
    )
}
// Win32 이름 해석을 건너뛰는 경로 (nul 같은 예약 이름의 실제 파일)
fn literal_path(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};
    // 1. 끝의 점·공백 정리, 장치로 바뀌는 이름은 원문
    let is_device = |path: &Path| matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::DeviceNS(_)));
    let full = std::path::absolute(path)
        .ok()
        .filter(|full| !is_device(full))
        .unwrap_or_else(|| path.to_path_buf());

    // 2. \\?\ 접두사
    let mut components = full.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return full;
    };
    let mut literal = match prefix.kind() {
        Prefix::Disk(drive) => std::ffi::OsString::from(format!(r"\\?\{}:", char::from(drive))),
        Prefix::UNC(server, share) => {
            let mut root = std::ffi::OsString::from(r"\\?\UNC\");
            root.push(server);
            root.push(r"\");
            root.push(share);
            root
        }
        _ => return full,
    };
    literal.push(components.as_path());
    PathBuf::from(literal)
}
fn timestamp(value: Option<std::time::SystemTime>) -> Option<u64> {
    value
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::make_temp_dir;

    #[cfg(windows)]
    const FILE_SHARE_READ: u32 = 1;

    fn stat_one(path: &Path, extra: Value) -> Value {
        let mut args = json!({ "paths": [path.display().to_string()] });
        for (key, value) in extra.as_object().unwrap() {
            args[key] = value.clone();
        }
        let result = info_item(
            &json!({ "path": path.display().to_string() }),
            false,
            ContentProbe {
                lines: bool_field(&args, "lines", false),
                hash: args.get("hash").is_some(),
            },
        );
        assert!(!result.is_error, "{result:?}");
        result.structured.unwrap()
    }

    #[test]
    fn path_stat_text_shows_local_time_and_the_given_path() {
        let probe = ContentProbe {
            lines: true,
            hash: false,
        };
        // 상대 경로는 서버 작업 디렉터리 기준
        for (given, kind) in [("Cargo.toml", " bytes"), ("src", "directory")] {
            let modified = std::fs::metadata(given).unwrap().modified().unwrap();
            let result = info_item(&json!({ "path": given }), false, probe);
            let text = first_text(&result);
            let stamp = format!("{kind} modified={}", format_rfc3339_local(modified));
            assert!(text.starts_with(&format!("{given}: ")), "{text}");
            assert!(text.contains(&stamp), "{text}");
            let data = result.structured.unwrap();
            assert_eq!(data["path"], given, "{data}");
            assert!(data["modified"].is_null() && data["isDirectory"].is_null());
        }
    }
    #[test]
    fn path_stat_counts_lines_and_hashes() {
        let dir = make_temp_dir("rust-fs-mcp-stat-lines");
        let both = json!({ "lines": true, "hash": "sha256" });
        // (이름, 내용, lineCount, crlfLines, lfLines, finalNewline)
        type LineCase<'a> = (&'a str, &'a [u8], u64, u64, u64, bool);
        let cases: [LineCase; 4] = [
            ("crlf.txt", b"a\r\nb\r\n", 2, 2, 0, true),
            ("mixed.txt", b"a\nb\r\nc", 3, 1, 1, false),
            ("empty.txt", b"", 0, 0, 0, false),
            ("bom.txt", b"\xEF\xBB\xBFx\n", 1, 0, 1, true),
        ];
        for (name, body, lines, crlf, lf, final_newline) in cases {
            let path = dir.join(name);
            std::fs::write(&path, body).unwrap();
            let stat = stat_one(&path, both.clone());
            assert_eq!(stat["lineCount"], lines, "{name}");
            assert_eq!(stat["crlfLines"], crlf, "{name}");
            assert_eq!(stat["lfLines"], lf, "{name}");
            assert_eq!(stat["finalNewline"], final_newline, "{name}");
            assert_eq!(stat["encoding"], "UTF-8", "{name}");
        }
        let empty = stat_one(&dir.join("empty.txt"), both.clone());
        assert_eq!(
            empty["sha256"],
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );

        // 64 KiB 경계에 걸친 \r\n 과 잘린 표본 끝 한글
        let mut boundary = "가".repeat(SCAN_CHUNK_BYTES / 3).into_bytes();
        boundary.truncate(SCAN_CHUNK_BYTES - 1);
        boundary.resize(SCAN_CHUNK_BYTES - 1, b'x');
        boundary.extend_from_slice("\r\n가가\n".as_bytes());
        let path = dir.join("boundary.txt");
        std::fs::write(&path, &boundary).unwrap();
        let stat = stat_one(&path, json!({ "lines": true }));
        assert_eq!(stat["crlfLines"], 1);
        assert_eq!(stat["lfLines"], 1);
        assert_eq!(stat["lineCount"], 2);
        assert!(stat.get("sha256").is_none());

        // EUC-KR, UTF-16LE BOM, 바이너리
        let euc = dir.join("euc.txt");
        std::fs::write(&euc, b"\xC7\xD1\xB1\xDB\r\nab\r\n").unwrap();
        let stat = stat_one(&euc, json!({ "lines": true }));
        assert_eq!(stat["encoding"], "EUC-KR");
        assert_eq!(stat["crlfLines"], 2);
        let utf16 = dir.join("utf16.txt");
        std::fs::write(&utf16, b"\xFF\xFEa\x00\r\x00\n\x00b\x00").unwrap();
        let stat = stat_one(&utf16, json!({ "lines": true }));
        assert_eq!(stat["encoding"], "UTF-16LE");
        assert_eq!(stat["lineCount"], 2);
        assert_eq!(stat["crlfLines"], 1);
        let bare16: Vec<u8> = "가a\r\nb\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        let bare = dir.join("utf16-nobom.txt");
        std::fs::write(&bare, &bare16).unwrap();
        let stat = stat_one(&bare, json!({ "lines": true }));
        assert_eq!(stat["encoding"], "UTF-16LE");
        assert_eq!(stat["lineCount"], 2);
        assert_eq!(stat["crlfLines"], 2);
        // 64 KiB 표본 경계에 걸친 EUC-KR 쌍과 UTF-16 서로게이트 쌍
        let mut euc_edge = vec![b'a'];
        for _ in 0..(SCAN_CHUNK_BYTES / 2) {
            euc_edge.extend_from_slice(&[0xC7, 0xD1]);
        }
        let euc_edge_path = dir.join("euc-edge.txt");
        std::fs::write(&euc_edge_path, &euc_edge).unwrap();
        let stat = stat_one(&euc_edge_path, json!({ "lines": true }));
        assert_eq!(stat["encoding"], "EUC-KR");
        assert!(stat.get("lossy").is_none());
        let mut utf16_edge: Vec<u8> = "a\n"
            .repeat(SCAN_CHUNK_BYTES / 4 - 1)
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        utf16_edge.extend("\u{1F600}\n".encode_utf16().flat_map(u16::to_le_bytes));
        utf16_edge.splice(0..0, [b'a', 0]);
        let utf16_edge_path = dir.join("utf16-edge.txt");
        std::fs::write(&utf16_edge_path, &utf16_edge).unwrap();
        let stat = stat_one(&utf16_edge_path, json!({ "lines": true }));
        assert_eq!(stat["encoding"], "UTF-16LE");
        assert_eq!(stat["lineCount"], SCAN_CHUNK_BYTES / 4);
        let binary = dir.join("bin.dat");
        std::fs::write(&binary, b"ab\x00cd").unwrap();
        let stat = stat_one(&binary, both.clone());
        assert_eq!(stat["binary"], true);
        assert!(stat.get("lineCount").is_none());
        assert_eq!(stat["sha256"].as_str().unwrap().len(), 64);

        // 디렉터리는 새 필드 없음, 잘못된 hash 는 호출 오류
        let stat = stat_one(&dir, both);
        assert!(stat.get("lineCount").is_none() && stat.get("sha256").is_none());
        let wrong =
            handle_get_path_info(&json!({ "paths": [dir.display().to_string()], "hash": "md5" }));
        assert!(wrong.is_error);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn text_with_a_nul_gap_is_counted_and_binary_is_not() {
        let dir = make_temp_dir("rust-fs-mcp-stat-nul");
        let ruler = "─".repeat(25);
        let korean = format!("/* {ruler} */\n// 주문 목록\n\0\0\0\0int a;\n");
        let korean = encoding_rs::EUC_KR.encode(&korean).0;
        let long = [&[0; 916], "한글 줄\n".repeat(20_000).as_bytes()].concat();
        let cases: [(&[u8], Option<u64>, &str); 5] = [
            (b"start line\n\0\0\0\0needle\n", Some(2), "UTF-8"),
            (&korean, Some(3), "EUC-KR"),
            (&long, Some(20_000), "UTF-8"),
            (b"\x89PNG\0\x01\x02needle\n", None, ""),
            (b"needle\n\0\x01\x02\n", None, ""),
        ];
        let path = dir.join("sample.log");
        for (index, (bytes, count, encoding)) in cases.into_iter().enumerate() {
            std::fs::write(&path, bytes).unwrap();
            let stat = stat_one(&path, json!({ "lines": true }));
            assert_eq!(stat["lineCount"].as_u64(), count, "{index}: {stat}");
            assert_eq!(stat["encoding"].as_str().unwrap_or_default(), encoding);
            assert_eq!(stat["binary"] == true, count.is_none(), "{index}");
            assert!(stat.get("lossy").is_none(), "{index}");
            assert_eq!(text_line_count(&path).unwrap(), count, "{index}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn copy_then_remove_moves_file_and_dir() {
        let dir = make_temp_dir("rust-fs-mcp-xdev-move");
        let src_file = dir.join("a.txt");
        std::fs::write(&src_file, "payload").unwrap();
        let dst_file = dir.join("b.txt");
        copy_then_remove(&src_file, &dst_file, false).unwrap();
        assert!(!src_file.exists());
        assert_eq!(std::fs::read_to_string(&dst_file).unwrap(), "payload");
        assert!(copy_then_remove(&dst_file, &dir.join("none").join("c.txt"), false).is_err());
        assert_eq!(std::fs::read_to_string(&dst_file).unwrap(), "payload");
        let src_dir = dir.join("srcdir");
        std::fs::create_dir_all(src_dir.join("inner")).unwrap();
        std::fs::write(src_dir.join("inner").join("f.txt"), "x").unwrap();
        let dst_dir = dir.join("dstdir");
        copy_then_remove(&src_dir, &dst_dir, false).unwrap();
        assert!(!src_dir.exists());
        assert_eq!(
            std::fs::read_to_string(dst_dir.join("inner").join("f.txt")).unwrap(),
            "x"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // 폴더 링크 (Windows 정션, 그 밖 심링크)
    fn link_dir(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .args([link, target])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
        #[cfg(not(windows))]
        std::os::unix::fs::symlink(target, link).unwrap();
    }
    fn move_one(source: &Path, destination: &Path, force: bool) -> RawResult {
        move_item(&json!({
            "source": source.display().to_string(),
            "destination": destination.display().to_string(),
            "force": force
        }))
    }
    fn first_text(result: &RawResult) -> String {
        result.content[0]["text"].as_str().unwrap().to_string()
    }

    #[test]
    fn move_keeps_an_existing_destination_without_force() {
        let dir = make_temp_dir("rust-fs-mcp-move-exists");
        let (source, kept) = (dir.join("src.txt"), dir.join("dst.txt"));
        std::fs::write(&source, "new").unwrap();
        std::fs::write(&kept, "important").unwrap();
        let refused = move_one(&source, &kept, false);
        assert!(refused.is_error, "{refused:?}");
        assert!(first_text(&refused).contains("force: true"), "{refused:?}");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "important");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), "new");

        // 폴더와 끊긴 링크도 기존 대상
        std::fs::create_dir(dir.join("folder")).unwrap();
        assert!(move_one(&source, &dir.join("folder"), false).is_error);
        std::fs::create_dir(dir.join("gone")).unwrap();
        link_dir(&dir.join("gone"), &dir.join("dangling"));
        std::fs::remove_dir(dir.join("gone")).unwrap();
        assert!(move_one(&source, &dir.join("dangling"), false).is_error);
        assert!(std::fs::symlink_metadata(dir.join("dangling")).is_ok());

        // force 교체
        let forced = move_one(&source, &kept, true);
        assert!(!forced.is_error, "{forced:?}");
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "new");
        assert!(!source.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn move_renames_letter_case_only() {
        let dir = make_temp_dir("rust-fs-mcp-move-case");
        std::fs::write(dir.join("name.txt"), "x").unwrap();
        std::fs::create_dir(dir.join("folder")).unwrap();
        for (from, to) in [("name.txt", "Name.TXT"), ("folder", "Folder")] {
            let renamed = move_one(&dir.join(from), &dir.join(to), false);
            assert!(!renamed.is_error, "{renamed:?}");
            let names: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .flatten()
                .map(|entry| entry.file_name())
                .collect();
            assert!(names.iter().any(|name| name == to), "{names:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn cross_volume_move_refuses_links_and_keeps_the_source() {
        let dir = make_temp_dir("rust-fs-mcp-xdev-links");
        let (real, source) = (dir.join("real"), dir.join("source"));
        std::fs::create_dir_all(source.join("inner")).unwrap();
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), "keep").unwrap();
        std::fs::write(source.join("f.txt"), "f").unwrap();
        link_dir(&real, &source.join("inner").join("link"));
        let error = copy_then_remove(&source, &dir.join("moved"), false).unwrap_err();
        assert!(error.contains("link"), "{error}");
        // 링크 자체의 이동
        let top = dir.join("top");
        link_dir(&real, &top);
        assert!(copy_then_remove(&top, &dir.join("moved"), false).is_err());
        assert!(std::fs::symlink_metadata(&top).is_ok());

        assert!(std::fs::symlink_metadata(dir.join("moved")).is_err());
        assert!(source.join("f.txt").exists());
        assert!(std::fs::symlink_metadata(source.join("inner").join("link")).is_ok());
        assert_eq!(
            std::fs::read_to_string(real.join("keep.txt")).unwrap(),
            "keep"
        );
        // 기존 대상과 임시 사본
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        std::fs::write(dir.join("b.txt"), "b").unwrap();
        assert!(copy_then_remove(&dir.join("a.txt"), &dir.join("b.txt"), false).is_err());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "b");
        assert!(copy_then_remove(&source.join("f.txt"), &dir.join("b.txt"), true).is_ok());
        assert_eq!(std::fs::read_to_string(dir.join("b.txt")).unwrap(), "f");
        let staged = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(staged, 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 관리 공유로 만든 실제 볼륨 간 이동 (공유가 없으면 생략)
    #[cfg(windows)]
    #[test]
    fn share_alias_moves_never_lose_the_source() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = make_temp_dir("rust-fs-mcp-share-move");
        let text = dir.display().to_string();
        let share = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        std::fs::write(dir.join("a.txt"), "only copy").unwrap();
        if !share.join("a.txt").exists() {
            eprintln!("skipped: no administrative share for {text}");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        // 같은 파일의 두 표기
        for force in [false, true] {
            let result = move_one(&share.join("a.txt"), &dir.join("a.txt"), force);
            assert!(result.is_error, "{result:?}");
            assert_eq!(
                std::fs::read_to_string(dir.join("a.txt")).unwrap(),
                "only copy"
            );
        }
        // 원본 안쪽 대상
        let tree = dir.join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("f.txt"), "f").unwrap();
        let nested = move_one(&share.join("tree"), &tree.join("inside"), false);
        assert!(nested.is_error, "{nested:?}");
        assert_eq!(std::fs::read_to_string(tree.join("f.txt")).unwrap(), "f");
        assert!(!tree.join("inside").exists());
        // 링크가 든 폴더
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), "keep").unwrap();
        link_dir(&real, &tree.join("link"));
        let linked = move_one(&share.join("tree"), &dir.join("moved"), false);
        assert!(linked.is_error, "{linked:?}");
        assert!(std::fs::symlink_metadata(tree.join("link")).is_ok());
        assert_eq!(
            std::fs::read_to_string(real.join("keep.txt")).unwrap(),
            "keep"
        );
        // 복사 도중 실패 (공유 서버는 예약 이름을 열지 못함)
        std::fs::remove_dir(tree.join("link")).unwrap();
        let reserved = literal_path(&tree.join("nul"));
        std::fs::write(&reserved, "device name").unwrap();
        let broken = move_one(&share.join("tree"), &dir.join("moved"), false);
        assert!(broken.is_error, "{broken:?}");
        assert!(
            first_text(&broken).contains("nothing was moved"),
            "{broken:?}"
        );
        assert_eq!(std::fs::read_to_string(tree.join("f.txt")).unwrap(), "f");
        assert_eq!(std::fs::read_to_string(&reserved).unwrap(), "device name");
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["a.txt", "real", "tree"]);
        // 정상 이동
        std::fs::remove_file(&reserved).unwrap();
        let moved = move_one(&share.join("tree"), &dir.join("moved"), false);
        assert!(!moved.is_error, "{moved:?}");
        assert!(!tree.exists());
        let arrived = dir.join("moved").join("f.txt");
        assert_eq!(std::fs::read_to_string(&arrived).unwrap(), "f");
        // 복사는 끝났지만 원본을 지울 수 없음 (삭제 공유 없이 열린 파일)
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&arrived)
            .unwrap();
        let kept = move_one(&share.join("moved"), &dir.join("again"), false);
        assert!(kept.is_error, "{kept:?}");
        assert!(first_text(&kept).contains("copied in full"), "{kept:?}");
        for folder in ["moved", "again"] {
            let file = dir.join(folder).join("f.txt");
            assert_eq!(std::fs::read_to_string(file).unwrap(), "f");
        }
        drop(held);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 공유와 FAT 계열은 읽기 전용 항목을 지우지 않음 (git 객체)
    #[cfg(windows)]
    #[test]
    fn read_only_trees_move_across_volumes() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = make_temp_dir("rust-fs-mcp-share-readonly");
        let text = dir.display().to_string();
        let share = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        let objects = dir.join("repo").join("objects").join("ab");
        std::fs::create_dir_all(&objects).unwrap();
        if !share.join("repo").exists() {
            eprintln!("skipped: no administrative share for {text}");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let set_readonly = |path: &Path| {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        };
        let is_readonly = |path: &Path| std::fs::metadata(path).unwrap().permissions().readonly();

        // 1. 읽기 전용 파일·폴더와 같은 파일의 다른 이름
        let (object, twin) = (objects.join("cdef"), dir.join("twin"));
        std::fs::write(&object, "blob").unwrap();
        std::fs::write(objects.join("plain"), "plain").unwrap();
        std::fs::hard_link(&object, &twin).unwrap();
        set_readonly(&object);
        set_readonly(&objects);
        let moved = move_one(&share.join("repo"), &dir.join("moved"), false);
        assert!(!moved.is_error, "{moved:?}");
        assert!(!dir.join("repo").exists());
        let arrived = dir.join("moved").join("objects").join("ab");
        assert_eq!(
            std::fs::read_to_string(arrived.join("cdef")).unwrap(),
            "blob"
        );
        assert!(is_readonly(&arrived.join("cdef")) && is_readonly(&arrived));
        assert!(!is_readonly(&arrived.join("plain")));
        assert!(is_readonly(&twin));

        // 2. 파일 하나
        let single = move_one(&share.join("twin"), &dir.join("single"), false);
        assert!(!single.is_error, "{single:?}");
        assert!(!twin.exists() && is_readonly(&dir.join("single")));

        // 3. 지울 수 없는 원본은 읽기 전용 그대로
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(arrived.join("cdef"))
            .unwrap();
        let kept = move_one(&share.join("moved"), &dir.join("again"), false);
        assert!(first_text(&kept).contains("copied in full"), "{kept:?}");
        assert!(first_text(&kept).contains("cdef"), "{kept:?}");
        for folder in ["moved", "again"] {
            let file = dir.join(folder).join("objects").join("ab").join("cdef");
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "blob");
            assert!(is_readonly(&file), "{folder}");
        }
        drop(held);

        // 4. 도중에 실패한 이동은 읽기 전용 임시 사본도 남기지 않음
        let reserved = literal_path(&arrived.join("nul"));
        std::fs::write(&reserved, "device name").unwrap();
        let broken = move_one(&dir.join("moved"), &share.join("target"), false);
        assert!(
            first_text(&broken).contains("nothing was moved"),
            "{broken:?}"
        );
        assert!(!first_text(&broken).contains("partial copy"), "{broken:?}");
        assert_eq!(
            std::fs::read_to_string(arrived.join("cdef")).unwrap(),
            "blob"
        );
        let mut left: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["again", "moved", "single"]);
        std::fs::remove_file(&reserved).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn a_stopped_tree_removal_says_how_much_is_gone() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = make_temp_dir("rust-fs-mcp-remove-partial");
        let tree = dir.join("tree");
        std::fs::create_dir_all(tree.join("a")).unwrap();
        std::fs::create_dir_all(tree.join("b")).unwrap();
        for index in 0..20 {
            std::fs::write(tree.join("a").join(format!("{index}.txt")), "x").unwrap();
        }
        let held = tree.join("b").join("held.txt");
        std::fs::write(&held, "x").unwrap();
        let remove = || {
            let path = tree.display().to_string();
            remove_item(&json!({ "path": path, "recursive": true, "force": true }))
        };
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&held)
            .unwrap();

        // 1. 일부만 지워진 뒤 (루트, a, b, 파일 21개)
        let stopped = remove();
        assert!(stopped.is_error, "{stopped:?}");
        let text = stopped.content[0]["text"].as_str().unwrap();
        let left = list_tree(&tree).unwrap();
        let left = left.dirs.len() + left.files.len();
        assert!(left < 24, "{left}");
        let gone = format!(
            "; {} of 24 entries were removed, {left} are left",
            24 - left
        );
        assert!(text.contains(&gone), "{text}");

        // 2. 아무것도 지우지 못한 호출
        assert!(remove().is_error);
        let idle = remove();
        assert!(idle.is_error && held.exists(), "{idle:?}");
        let text = idle.content[0]["text"].as_str().unwrap();
        assert!(!text.contains("were removed"), "{text}");
        drop(holder);
        assert!(!remove().is_error);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 읽기 전용은 force 없이 제거 (로컬 NTFS 와 같은 결과)
    #[cfg(windows)]
    #[test]
    fn read_only_entries_are_removed_from_shares() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = make_temp_dir("rust-fs-mcp-share-remove");
        let text = dir.display().to_string();
        let share = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        if !share.exists() {
            eprintln!("skipped: no administrative share for {text}");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let set_readonly = |path: &Path| {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_readonly(true);
            std::fs::set_permissions(path, permissions).unwrap();
        };
        let remove = |path: &Path| {
            remove_item(&json!({ "path": path.display().to_string(), "recursive": true }))
        };

        // 1. 파일 하나 (로컬과 공유)
        for root in [&dir, &share] {
            let file = dir.join("one.txt");
            std::fs::write(&file, "one").unwrap();
            set_readonly(&file);
            let removed = remove(&root.join("one.txt"));
            assert!(!removed.is_error, "{removed:?}");
            assert!(!file.exists());
        }

        // 2. 읽기 전용 폴더와 링크가 든 트리 (링크 대상과 옆 파일 유지)
        let (outside, tree) = (dir.join("outside"), dir.join("tree"));
        let objects = tree.join("objects");
        std::fs::create_dir_all(&objects).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "keep").unwrap();
        std::fs::write(objects.join("blob"), "blob").unwrap();
        std::fs::write(objects.join("plain"), "plain").unwrap();
        link_dir(&outside, &tree.join("link"));
        for path in [&objects.join("blob"), &objects, &outside.join("keep.txt")] {
            set_readonly(path);
        }

        // 3. 열려 있어 남는 파일은 읽기 전용 그대로
        let held = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(objects.join("blob"))
            .unwrap();
        let kept = remove(&share.join("tree"));
        assert!(kept.is_error, "{kept:?}");
        let blob = std::fs::metadata(objects.join("blob")).unwrap();
        assert!(blob.permissions().readonly());
        drop(held);

        // 4. 풀린 뒤 전체 제거
        let removed = remove(&share.join("tree"));
        assert!(!removed.is_error, "{removed:?}");
        assert!(!tree.exists());
        let kept = std::fs::metadata(outside.join("keep.txt")).unwrap();
        assert!(kept.permissions().readonly());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn missing_paths_name_the_nearest_entries() {
        let dir = make_temp_dir("rust-fs-mcp-missing-hint");
        std::fs::write(dir.join("report-final.md"), "x").unwrap();
        let missing = dir.join("report-fnal.md").display().to_string();
        let target = dir.join("other").display().to_string();
        let probe = ContentProbe {
            lines: false,
            hash: false,
        };
        for result in [
            copy_item(&json!({ "source": missing, "destination": target })),
            move_item(&json!({ "source": missing, "destination": target })),
            remove_item(&json!({ "path": missing })),
            info_item(&json!({ "path": missing }), false, probe),
        ] {
            let text = first_text(&result);
            assert!(
                text.contains(&format!("Path does not exist: {missing}; nearest existing"))
                    && text.ends_with("closest entries: report-final.md"),
                "{text}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn source_files_created_after_the_copy_are_kept() {
        let dir = make_temp_dir("rust-fs-mcp-move-late");
        let source = dir.join("source");
        let late = source.join("inner").join("late.txt");
        std::fs::create_dir_all(source.join("inner")).unwrap();
        std::fs::write(source.join("inner").join("a.txt"), "a").unwrap();
        let listing = list_tree(&source).unwrap();

        std::fs::write(&late, "late").unwrap();
        let error = remove_listed(&source, &listing).unwrap_err();
        assert!(error.contains("inner"), "{error}");
        assert_eq!(std::fs::read_to_string(&late).unwrap(), "late");

        // 이미 없는 항목은 통과
        std::fs::remove_file(&late).unwrap();
        remove_listed(&source, &listing).unwrap();
        assert!(!source.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn dangling_links_are_seen_moved_and_removed() {
        let dir = make_temp_dir("rust-fs-mcp-dangling");
        let (gone, link, moved) = (dir.join("gone"), dir.join("link"), dir.join("moved"));
        std::fs::create_dir(&gone).unwrap();
        link_dir(&gone, &link);
        std::fs::remove_dir(&gone).unwrap();

        let probe = ContentProbe {
            lines: false,
            hash: false,
        };
        let stat = info_item(&json!({ "path": link.display().to_string() }), false, probe);
        let text = first_text(&stat);
        assert!(
            text.contains(": link to ") && text.contains("gone, target unreachable: "),
            "{text}"
        );
        let copied = copy_item(&json!({
            "source": link.display().to_string(),
            "destination": dir.join("copy").display().to_string(),
            "recursive": true
        }));
        assert!(first_text(&copied).contains("Link target does not exist"));
        let renamed = move_one(&link, &moved, false);
        assert!(!renamed.is_error, "{renamed:?}");
        assert!(std::fs::symlink_metadata(&link).is_err());

        let removal = json!({ "path": moved.display().to_string(), "force": true });
        let removed = remove_item(&removal).structured.unwrap();
        assert_eq!(removed["removed"], true);
        assert!(std::fs::symlink_metadata(&moved).is_err());
        let absent = remove_item(&removal).structured.unwrap();
        assert_eq!(absent["removed"], false);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn removing_a_link_keeps_its_target() {
        let dir = make_temp_dir("rust-fs-mcp-remove-link");
        let real = dir.join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("keep.txt"), "keep").unwrap();
        let holder = dir.join("holder");
        std::fs::create_dir(&holder).unwrap();
        for recursive in [false, true] {
            link_dir(&real, &dir.join("link"));
            let removed = remove_item(&json!({
                "path": dir.join("link").display().to_string(),
                "recursive": recursive
            }));
            assert!(!removed.is_error, "{removed:?}");
            assert!(std::fs::symlink_metadata(dir.join("link")).is_err());
        }
        link_dir(&real, &holder.join("link"));
        let removed = remove_item(&json!({
            "path": holder.display().to_string(),
            "recursive": true
        }));
        assert!(!removed.is_error, "{removed:?}");
        assert!(!holder.exists());
        assert_eq!(
            std::fs::read_to_string(real.join("keep.txt")).unwrap(),
            "keep"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn reserved_name_files_are_seen_and_removed() {
        let dir = make_temp_dir("rust-fs-mcp-reserved");
        let path = dir.join("nul");
        let on_disk = PathBuf::from(format!(r"\\?\{}", path.display()));
        std::fs::write(&on_disk, "abc").unwrap();
        assert_eq!(stat_one(&path, json!({}))["len"], 3);
        let removed = remove_item(&json!({ "path": path.display().to_string(), "force": true }));
        assert_eq!(
            removed.structured.as_ref().unwrap()["removed"],
            true,
            "{removed:?}"
        );
        assert!(std::fs::symlink_metadata(&on_disk).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn copy_names_the_links_it_skips() {
        let dir = make_temp_dir("rust-fs-mcp-copy-links");
        let (real, source) = (dir.join("real"), dir.join("source"));
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(&source).unwrap();
        std::fs::write(real.join("keep.txt"), "keep").unwrap();
        std::fs::write(source.join("f.txt"), "f").unwrap();
        link_dir(&real, &source.join("linked"));
        let copied = copy_item(&json!({
            "source": source.display().to_string(),
            "destination": dir.join("copy").display().to_string(),
            "recursive": true
        }));
        assert!(!copied.is_error, "{copied:?}");
        assert!(first_text(&copied).contains("linked"), "{copied:?}");
        assert_eq!(copied.structured.unwrap()["skippedLinks"], 1);
        assert_eq!(
            std::fs::read_to_string(dir.join("copy").join("f.txt")).unwrap(),
            "f"
        );
        assert!(std::fs::symlink_metadata(dir.join("copy").join("linked")).is_err());

        // 자기 자신 덮어쓰기
        let file = source.join("f.txt").display().to_string();
        let onto = copy_item(&json!({ "source": file, "destination": file, "force": true }));
        assert!(onto.is_error);
        assert_eq!(std::fs::read_to_string(source.join("f.txt")).unwrap(), "f");
        assert_eq!(
            std::fs::read_to_string(real.join("keep.txt")).unwrap(),
            "keep"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

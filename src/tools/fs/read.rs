//! read.rs
//! tools::fs::read
//!
//! read-whole-files handler: text windows, legacy encodings, directories, images, binaries, and isUrl reads.
//! An isUrl PDF gives the text of its pages (tools::web::pdf); a response without readable text
//! (non-2xx, challenge, other binary, empty) is an error.
//!

use super::convert::{image_to_webp, light_image, parse_pages, pdf_text};
use super::shared::{OpenFailure, open_regular_file, read_items, usize_field, window_line_count};
use crate::core::batch::{
    BatchItem, BatchPlan, READ_PLAN, create_batch_response, run_batch_parallel,
};
use crate::core::config::describe_nearby;
use crate::core::encoding::{LineDecoder, NulText, decode_bytes, looks_utf16, sniff_nul_at};
use crate::core::response::RawResult;
use crate::core::web::{DumpMode, FetchOptions, FetchedPage, binary_body, http_fetch, render_html};
use crate::tools::args::common::{bool_field, char_byte_index, readable_path};
use crate::tools::web::{is_pdf, read_pdf_pages};
use base64::{Engine as _, engine::general_purpose};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::fs;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

// 이 크기를 넘는 png/jpg/gif/webp 원본은 magick 으로 2000px WebP 축소 (API 이미지 5 MB 한도)
const NATIVE_IMAGE_MAX_BYTES: usize = 5_000_000;
// 호출 1건의 이미지 원본 합계 상한: base64 약 12 MB 로 클라이언트 stdio 한 줄 한도(16 MiB) 아래를 유지
const IMAGE_CALL_MAX_BYTES: usize = 9_000_000;
// 이미지 형식을 가리는 앞부분
const IMAGE_HEAD_BYTES: u64 = 12;
// 이미지 축소는 magick 프로세스마다 여러 코어를 써서 넷까지만 함께
const SHRINK_PLAN: BatchPlan = BatchPlan {
    min_parallel: 2,
    max_workers: 4,
};
// 창 읽기의 판독 단위
const WINDOW_CHUNK_BYTES: usize = 64 * 1024;
// isUrl 오류에 싣는 본문 앞부분 글자 수
const URL_SNIPPET_CHARS: usize = 600;

enum SliceRead {
    Text {
        content: String,
        line_count: usize,
        // Total file byte length, supplied by the caller's fs::metadata (read_ascii_slice
        // seeks to the window and no longer scans to EOF, so it cannot count total bytes itself).
        byte_size: u64,
    },
    NonAscii,
}
// 1. File read tool -----------------------------------------------------------
pub fn handle_read_whole_files(args: &Value) -> RawResult {
    let allow_missing = bool_field(args, "allowMissing", false);
    let items = read_items(args);
    if items.is_empty() {
        return RawResult::error(
            "paths or items is required (e.g. {\"paths\":[\"C:/absolute/file\"]})",
        );
    }
    let mut results = run_batch_parallel(&items, READ_PLAN, move |item| {
        read_item(item, allow_missing)
    });
    fit_image_budget(&mut results);
    create_batch_response("read-whole-files", results, true)
}
// 이미지 합계가 상한을 넘으면 큰 이미지부터 2000px WebP 로 줄인다 (한 줄 초과 시 클라이언트가 연결을 끊음)
fn fit_image_budget(results: &mut [BatchItem]) {
    // 1. 이미지 원본 바이트 합계
    let image_bytes = |item: &BatchItem| {
        let is_image = item
            .result
            .content
            .first()
            .is_some_and(|block| block["type"] == "image");
        let bytes = item
            .result
            .structured
            .as_ref()
            .and_then(|structured| structured["bytes"].as_u64());
        if is_image {
            bytes.unwrap_or(0) as usize
        } else {
            0
        }
    };
    let mut total: usize = results.iter().map(image_bytes).sum();
    if total <= IMAGE_CALL_MAX_BYTES {
        return;
    }

    // 2. 큰 순서의 축소 대상 (이미 축소·변환했거나 손실 사본인 이미지 제외)
    let mut order = Vec::new();
    for (index, item) in results.iter().enumerate() {
        let Some(structured) = item.result.structured.as_ref() else {
            continue;
        };
        if image_bytes(item) > 0
            && structured["downscaledFrom"].is_null()
            && structured["convertedFrom"].is_null()
            && structured["lossyFrom"].is_null()
        {
            order.push(index);
        }
    }
    order.sort_by_key(|&index| std::cmp::Reverse(image_bytes(&results[index])));

    // 3. 절반으로 준다고 보고 모자란 만큼 함께 변환, 상한에 들 때까지 큰 순서로 반영
    let mut left = order.as_slice();
    while total > IMAGE_CALL_MAX_BYTES && !left.is_empty() {
        let mut expected = total;
        let wave = left
            .iter()
            .take(SHRINK_PLAN.max_workers)
            .take_while(|&&index| {
                let is_short = expected > IMAGE_CALL_MAX_BYTES;
                expected -= image_bytes(&results[index]) / 2;
                is_short
            })
            .count();
        let (wave, rest) = left.split_at(wave);
        left = rest;
        let items: Vec<Value> = wave
            .iter()
            .filter_map(|&index| results[index].result.structured.clone())
            .collect();
        for (&index, shrunk) in
            wave.iter()
                .zip(run_batch_parallel(&items, SHRINK_PLAN, shrink_item))
        {
            let before = image_bytes(&results[index]);
            let after = image_bytes(&shrunk);
            if shrunk.result.is_error {
                // 축소 실패는 원본 유지: 전송 한도는 jsonrpc 서버의 응답 크기 가드가 지킨다
                eprintln!(
                    "rust-fs-mcp: image budget shrink failed: {:?}",
                    shrunk.result.content
                );
            }
            let is_smaller = (1..before).contains(&after);
            if total <= IMAGE_CALL_MAX_BYTES || !is_smaller {
                continue;
            }
            total = total - before + after;
            let result = &mut results[index].result;
            result.content = shrunk.result.content;
            let Some(structured) = result.structured.as_mut() else {
                continue;
            };
            let source_bytes = structured["sourceBytes"].as_u64();
            structured["downscaledFrom"] = json!(source_bytes.unwrap_or(before as u64));
            structured["bytes"] = json!(after);
            structured["mimeType"] = json!("image/webp");
        }
    }
}
// 이미지 항목의 구조화 결과(path, mimeType, reencodedFrom)를 받아 줄인 이미지 블록을 만든다
fn shrink_item(item: &Value) -> RawResult {
    let (Some(path), Some(mime_type)) = (item["path"].as_str(), item["mimeType"].as_str()) else {
        return RawResult::error("image path is missing");
    };
    // 디스크의 원본 형식 (무손실 사본은 보낸 형식과 다름)
    let coder = item["reencodedFrom"]
        .as_str()
        .unwrap_or(mime_type.trim_start_matches("image/"));
    let webp = match image_to_webp(Path::new(path), coder) {
        Ok(webp) => webp,
        Err(error) => return RawResult::error(format!("{path}: {error}")),
    };
    RawResult {
        content: vec![json!({
            "type": "image",
            "data": general_purpose::STANDARD.encode(&webp),
            "mimeType": "image/webp"
        })],
        structured: Some(json!({ "bytes": webp.len() })),
        is_error: false,
        meta: Map::new(),
    }
}
// Per-item whole-file cap. 0 is the disabled sentinel (every call site below only caps when
// this is > 0): whole-file reads return the full body regardless of size.
fn read_max_chars() -> usize {
    0
}
pub(super) fn read_item(item: &Value, allow_missing: bool) -> RawResult {
    if bool_field(item, "isUrl", false) {
        return read_url_item(item);
    }
    // 톱레벨 allowMissing 외에 아이템 단위 allowMissing 지정도 인정.
    let allow_missing = allow_missing || bool_field(item, "allowMissing", false);
    let Some(path) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a string");
    };

    let path = match readable_path(path) {
        Ok(path) => path,
        Err(error) => return RawResult::error(error),
    };
    let (mut file, metadata) = match open_regular_file(&path) {
        Ok(opened) => opened,
        Err(OpenFailure::Missing) if allow_missing => {
            return RawResult::structured(
                format!("Missing path: {}", path.display()),
                json!({ "path": path.display().to_string(), "missing": true }),
            );
        }
        Err(OpenFailure::Missing) => {
            return RawResult::error(format!(
                "Path does not exist: {}{}",
                path.display(),
                describe_nearby(&path)
            ));
        }
        Err(OpenFailure::Directory) => return read_directory(&path),
        Err(OpenFailure::Unreadable(error)) => {
            return RawResult::error(format!("Failed to read {}: {error}", path.display()));
        }
    };
    let image = match sniff_image(&path, &mut file) {
        Ok(image) => image,
        Err(error) => {
            return RawResult::error(format!("Failed to read {}: {error}", path.display()));
        }
    };
    if let Some(ImageKind::Sent(mime_type)) = image {
        return read_sent_image(&path, &mut file, mime_type);
    }

    // 변환 대상: 웹 밖 이미지 → WebP (magick), PDF → 쪽별 텍스트 (pdftotext)
    let extension = match image {
        Some(ImageKind::Converted(coder)) => coder.to_string(),
        _ => path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default(),
    };
    let pages = item.get("pages").and_then(Value::as_str);
    if pages.is_some() && extension != "pdf" {
        return RawResult::error(format!(
            "pages applies to PDF files only: {}",
            path.display()
        ));
    }
    let coder = match extension.as_str() {
        "tif" => Some("tiff"),
        "avif" | "heic" | "heif" | "bmp" | "tiff" | "ico" | "jxl" => Some(extension.as_str()),
        _ => None,
    };
    if let Some(coder) = coder {
        let webp = match image_to_webp(&path, coder) {
            Ok(webp) => webp,
            Err(error) => return RawResult::error(error),
        };
        return RawResult {
            content: vec![json!({
                "type": "image",
                "data": general_purpose::STANDARD.encode(&webp),
                "mimeType": "image/webp"
            })],
            structured: Some(json!({
                "path": path.display().to_string(),
                "bytes": webp.len(),
                "mimeType": "image/webp",
                "convertedFrom": extension,
                "sourceBytes": metadata.len()
            })),
            is_error: false,
            meta: Map::new(),
        };
    }
    if extension == "pdf" {
        let range = match pages.map(parse_pages).transpose() {
            Ok(range) => range,
            Err(error) => return RawResult::error(error),
        };
        let text = match pdf_text(&path, range) {
            Ok(text) => text,
            Err(error) => return RawResult::error(error),
        };
        // 절단 뒤 next: offset=N 이어 읽기 (문자 단위)
        let offset = usize_field(item, "offset", 0);
        let length = item
            .get("length")
            .and_then(Value::as_u64)
            .map(|value| value as usize);
        let mut window = slice_chars(&text, offset, length);
        window.push_str(&describe_past_end("file", &text, offset, length));
        let mut structured = json!({
            "path": path.display().to_string(),
            "pdf": true,
            "bytes": metadata.len(),
            "chars": text.chars().count()
        });
        if let Some(pages) = pages {
            structured["pages"] = json!(pages);
        }
        if offset > 0 {
            structured["offset"] = json!(offset);
        }
        return RawResult::structured(format!("{}:\n{window}", path.display()), structured);
    }

    let offset = usize_field(item, "offset", 0);
    let length = item
        .get("length")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    if offset > 0 || length.is_some() {
        // offset==0 은 seek(0)이 항상 안전(char/byte 위치가 같은 시작점)하므로 ASCII fast
        // path 를 먼저 시도한다. offset>0 인 byte seek 는 파일 앞부분에 non-ASCII 문자가
        // 있으면 char offset 과 byte 위치가 어긋나 엉뚱한 위치를 반환하는 correctness 버그가
        // 있어(테스트로 재현: "가나다ABCDEFGH" char offset=9 요청이 byte offset 9로 seek되어
        // 의도한 "GH" 대신 "AB"를 반환) 시도하지 않는다.
        if offset == 0 {
            match read_ascii_slice(&mut file, &path, 0, length, metadata.len()) {
                Ok(SliceRead::Text {
                    content,
                    line_count,
                    byte_size,
                }) => {
                    return RawResult::structured(
                        format!("{}:\n{}", path.display(), content),
                        json!({
                            "path": path.display().to_string(),
                            "bytes": byte_size,
                            "lineCount": line_count
                        }),
                    );
                }
                Ok(SliceRead::NonAscii) => {}
                Err(error) => return RawResult::error(error),
            }
        }
        // non-ASCII 파일(위 fast path 포기 포함)과 offset>0 은 증분 UTF-8 스트리밍으로 처리:
        // 전체 파일을 메모리에 올리지 않고 char offset 을 정확히 반영한다.
        // 이진이나 UTF-16 의 NUL 이 섞이면 None 반환, 아래 전체 읽기 폴백의 기존 binary
        // 판정을 그대로 탄다.
        if let Some(window) = read_text_window(&mut file, offset, length) {
            let mut structured = json!({
                "path": path.display().to_string(),
                "bytes": metadata.len(),
                "lineCount": window_line_count(&window.content),
                "offset": offset
            });
            if offset > 0 {
                structured["startLine"] = json!(window.start_line);
            }
            if window.nul_count > 0 {
                structured["nulBytesShownAsSpaces"] = json!(window.nul_count);
            }
            let past_end = window.whole_chars.map_or_else(String::new, |count| {
                format!("[no text at offset {offset}: the file has {count} characters]")
            });
            return RawResult::structured(
                format!("{}:\n{}{past_end}", path.display(), window.content),
                structured,
            );
        }
    }
    // Whole-file reads far past the cap (when read_max_chars() is raised above 0 again) stream
    // through read_ascii_slice instead of fs::read-ing the entire file: only the first max_chars
    // stay in memory while bytes/lineCount still cover the whole file. Non-ASCII files fall back
    // below. With the cap disabled this branch never triggers.
    let max_chars = read_max_chars();
    if max_chars > 0 && offset == 0 && length.is_none() && metadata.len() > (max_chars as u64) * 2 {
        match read_ascii_slice(&mut file, &path, 0, Some(max_chars), metadata.len()) {
            Ok(SliceRead::Text {
                content,
                line_count,
                byte_size,
            }) => {
                // ASCII: chars == bytes, and byte_size > 2*max_chars guarantees truncation.
                let total_chars = byte_size as usize;
                let body = format!(
                    "{}:\n{}\n[truncated: returned {max_chars} of {total_chars} chars; pass offset/length to read more]",
                    path.display(),
                    content
                );
                return RawResult::structured(
                    body,
                    json!({
                        "path": path.display().to_string(),
                        "bytes": byte_size,
                        "lineCount": line_count,
                        "truncated": true,
                        "returnedChars": max_chars,
                        "totalChars": total_chars
                    }),
                );
            }
            Ok(SliceRead::NonAscii) => {}
            Err(error) => return RawResult::error(error),
        }
    }
    // 윈도우 시도 후 처음부터 재독
    let mut bytes = Vec::new();
    let whole_read = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes));
    if let Err(error) = whole_read {
        return RawResult::error(format!("Failed to read {}: {error}", path.display()));
    }

    // UTF-16 우선 판정 (BOM 또는 무BOM 스니프, NUL 포함), 나머지는 NUL 구간이 있는 글과 이진
    let first_nul = memchr::memchr(0, &bytes).filter(|_| !looks_utf16(&bytes));
    let has_gaps = first_nul.is_some_and(|at| {
        let verdict = sniff_nul_at(&mut Cursor::new(&bytes), at as u64);
        matches!(verdict, Ok(Some(NulText::Gaps)))
    });
    if first_nul.is_some() && !has_gaps {
        return binary_result(&path, bytes);
    }
    let byte_len = bytes.len();
    let (text, encoding_label) = if has_gaps {
        // 구간이 자른 글자만 깨지게 줄과 구간 단위 디코딩
        let decoder = LineDecoder::for_bytes(&bytes);
        let mut text = String::with_capacity(bytes.len());
        let mut is_euc_kr = false;
        for part in bytes.split_inclusive(|byte| matches!(byte, b'\n' | 0)) {
            let (part, is_legacy) = decoder.decode(part);
            text.push_str(&part);
            is_euc_kr |= is_legacy;
        }
        (text, is_euc_kr.then_some("EUC-KR"))
    } else {
        // UTF-8 무복사, 그 외 재디코딩
        let decoded = decode_bytes(bytes);
        let label = decoded.legacy_label();
        (decoded.text, label)
    };

    // Replaces the line-slice cost of text.lines().count() with a SIMD newline scan (memchr).
    let lf_count = memchr::memchr_iter(b'\n', text.as_bytes()).count();
    let line_count = if text.is_empty() {
        0
    } else if text.ends_with('\n') {
        lf_count
    } else {
        lf_count + 1
    };

    // A whole-file read (no explicit length) past read_max_chars would be capped here; disabled
    // by default (read_max_chars() == 0). An explicit length is always honored exactly as
    // requested. chars().count() <= len(), so a byte-length pre-check skips the full char scan
    // for files that cannot exceed the cap — the common case.
    let maybe_over_cap =
        length.is_none() && max_chars > 0 && text.len().saturating_sub(offset) > max_chars;
    let total_chars = if maybe_over_cap {
        text.chars().count()
    } else {
        0
    };
    let truncated = maybe_over_cap && total_chars.saturating_sub(offset) > max_chars;
    let effective_length = if truncated { Some(max_chars) } else { length };
    // whole-read(offset 0·길이 미지정·미절단)는 slice_chars 의 전체 재복사를 피하고 text 를 그대로 본문에 씀
    let mut sliced: Cow<'_, str> = if offset == 0 && effective_length.is_none() {
        Cow::Borrowed(&text)
    } else {
        Cow::Owned(slice_chars(&text, offset, effective_length))
    };
    // 글자 수를 지키는 표시: NUL 하나를 공백 하나로
    let nul_count = if has_gaps {
        memchr::memchr_iter(0, sliced.as_bytes()).count()
    } else {
        0
    };
    if nul_count > 0 {
        sliced = Cow::Owned(sliced.replace('\0', " "));
    }

    let mut structured = json!({
        "path": path.display().to_string(),
        "bytes": byte_len,
        "lineCount": line_count
    });
    if offset > 0 {
        let skipped = &text.as_bytes()[..char_byte_index(&text, offset)];
        structured["offset"] = json!(offset);
        structured["startLine"] = json!(memchr::memchr_iter(b'\n', skipped).count() + 1);
    }
    if let Some(label) = encoding_label {
        structured["encoding"] = json!(label);
    }
    if nul_count > 0 {
        structured["nulBytesShownAsSpaces"] = json!(nul_count);
    }
    let past_end = describe_past_end("file", &text, offset, length);
    let body = if truncated {
        structured["truncated"] = json!(true);
        structured["returnedChars"] = json!(max_chars);
        structured["totalChars"] = json!(total_chars);
        format!(
            "{}:\n{}\n[truncated: returned {max_chars} of {total_chars} chars; pass offset/length to read more]",
            path.display(),
            sliced
        )
    } else {
        format!("{}:\n{}{past_end}", path.display(), sliced)
    };

    RawResult::structured(body, structured)
}
// 그대로 보내는 형식의 이미지 (가벼운 사본, 큰 원본 축소)
fn read_sent_image(path: &Path, file: &mut fs::File, mime_type: &str) -> RawResult {
    // 1. 원본 판독
    let mut bytes = Vec::new();
    let read = file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut bytes));
    if let Err(error) = read {
        return RawResult::error(format!("Failed to read {}: {error}", path.display()));
    }

    // 2. 가벼운 사본, 아니면 큰 원본 축소 (magick 이 없거나 실패하면 원본 그대로)
    let format = mime_type.trim_start_matches("image/");
    let light = light_image(path, &bytes)
        .filter(|light| light.is_lossy || bytes.len() <= NATIVE_IMAGE_MAX_BYTES);
    let is_oversized = light.is_none() && bytes.len() > NATIVE_IMAGE_MAX_BYTES;
    let shrunk = is_oversized
        .then(|| image_to_webp(path, format).ok())
        .flatten();
    let (data, sent_mime) = if let Some(light) = &light {
        (light.webp.as_slice(), "image/webp")
    } else if let Some(webp) = &shrunk {
        (webp.as_slice(), "image/webp")
    } else {
        (bytes.as_slice(), mime_type)
    };

    // 3. 원본과 다른 사본의 표시
    let mut structured = json!({
        "path": path.display().to_string(),
        "bytes": data.len(),
        "mimeType": sent_mime
    });
    if shrunk.is_some() {
        structured["downscaledFrom"] = json!(bytes.len());
    }
    if light.as_ref().is_some_and(|light| light.is_lossy) {
        structured["lossyFrom"] = json!(bytes.len());
    } else if light.is_some() {
        structured["reencodedFrom"] = json!(format);
        structured["sourceBytes"] = json!(bytes.len());
    }
    RawResult {
        content: vec![json!({
            "type": "image",
            "data": general_purpose::STANDARD.encode(data),
            "mimeType": sent_mime
        })],
        structured: Some(structured),
        is_error: false,
        meta: Map::new(),
    }
}
// isUrl routes through core::web: TLS-capable (HTTPS works), SSRF-guarded, and body-capped.
// Only a 2xx text or PDF body is a result; anything else is an error that names the next step.
fn read_url_item(item: &Value) -> RawResult {
    let Some(url) = item.get("path").and_then(Value::as_str) else {
        return RawResult::error("path must be a URL string");
    };

    let started = Instant::now();
    let opts = FetchOptions::default();
    let page = match http_fetch(url, &opts, false) {
        Ok(page) => page,
        Err(error) => return RawResult::error(error),
    };
    let is_served = page.challenge.is_none() && (200..300).contains(&page.status);
    let is_pdf_page = is_served && is_pdf(&page.body);
    let pages = item
        .get("pages")
        .and_then(Value::as_str)
        .filter(|_| is_pdf_page);
    let range = match pages.map(parse_pages).transpose() {
        Ok(range) => range,
        Err(error) => return RawResult::error(error),
    };
    let readable = match url_page_problem(&page) {
        Some(problem) if is_pdf_page => {
            let elapsed = started.elapsed().as_millis() as u64;
            let limits = FetchOptions {
                timeout_ms: opts.timeout_ms.saturating_sub(elapsed),
                ..opts
            };
            read_pdf_pages(&page.body, range, &limits)
                .map_err(|reason| format!("{problem} (text not read here: {reason})"))
        }
        Some(problem) => Err(problem),
        None => Ok(page.body_text()),
    };
    let content = match readable {
        Ok(content) => content,
        Err(problem) => return RawResult::error(problem),
    };
    let offset = usize_field(item, "offset", 0);
    let length = item
        .get("length")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let mut sliced = slice_chars(&content, offset, length);
    let noun = if is_pdf_page { "file" } else { "page" };
    sliced.push_str(&describe_past_end(noun, &content, offset, length));

    let mut structured = json!({
        "url": url,
        "finalUrl": page.final_url,
        "status": page.status,
        "contentType": page.content_type,
        "bytes": page.body.len()
    });
    if is_pdf_page {
        structured["pdf"] = json!(true);
        structured["chars"] = json!(content.chars().count());
    }
    if let Some(pages) = pages {
        structured["pages"] = json!(pages);
    }
    if offset > 0 {
        structured["offset"] = json!(offset);
    }
    RawResult::structured(format!("{url}:\n{sliced}"), structured)
}
// 읽을 글이 없는 응답의 원인과 다음 행동 (정상 글이면 None)
fn url_page_problem(page: &FetchedPage) -> Option<String> {
    let origin = format!("HTTP {} from {}", page.status, page.final_url);
    let binary = binary_body(&page.content_type, &page.body);
    if page.challenge.is_some() || !(200..300).contains(&page.status) {
        let mut text = origin;
        if let Some(label) = page.challenge {
            text.push_str(&format!("\nBlocked by: {label}"));
        }
        text.push_str(match (page.status, page.challenge) {
            (_, Some(_)) => {
                "\nHint: retry with fetch-page-text, which also tries alternate sources."
            }
            (401, None) => "\nHint: the resource requires authentication.",
            (403 | 429 | 503, None) => {
                "\nHint: likely a bot filter or rate limit; retry with fetch-page-text, which also tries alternate sources."
            }
            _ => "",
        });
        if binary.is_none() {
            let body = page.body_text();
            let readable = if page.is_html() {
                render_html(DumpMode::Text, &body, None).unwrap_or_default()
            } else {
                body
            };
            let readable = readable.trim();
            let snippet = &readable[..char_byte_index(readable, URL_SNIPPET_CHARS)];
            if !snippet.is_empty() {
                let mark = if snippet.len() < readable.len() {
                    "…"
                } else {
                    ""
                };
                text.push_str(&format!("\nBody snippet:\n{snippet}{mark}"));
            }
        }
        return Some(text);
    }
    if let Some(kind) = binary {
        return Some(format!(
            "{origin} is {kind} ({} bytes, {}), not text; save it with download-url-to-file, then open it with read-whole-files",
            page.body.len(),
            page.content_type
        ));
    }
    page.body_text().trim().is_empty().then(|| {
        format!("{origin} has nothing to read: the body is empty; check the URL, or retry with fetch-page-text and another userAgent")
    })
}
fn read_directory(path: &Path) -> RawResult {
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) => {
            return RawResult::error(format!("Failed to list {}: {error}", path.display()));
        }
    };

    let mut names = Vec::new();
    for entry in entries.flatten() {
        // file_type() reuses metadata the directory scan already produced; no per-entry stat.
        let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        let marker = if is_dir { "/" } else { "" };
        names.push(format!("{}{}", entry.file_name().to_string_lossy(), marker));
    }
    names.sort();

    // The entry list lives in the text body once; structured carries metadata only.
    RawResult::structured(
        format!("{}:\n{}", path.display(), names.join("\n")),
        json!({
            "path": path.display().to_string(),
            "entryCount": names.len(),
            "directory": true
        }),
    )
}
// 2. Image and binary payloads ------------------------------------------------
enum ImageKind {
    // 그대로 보내는 형식의 MIME
    Sent(&'static str),
    // magick 으로 바꿔 보내는 형식
    Converted(&'static str),
}
// 이름이 웹 이미지인 파일의 실제 형식. API 는 바이트와 다른 MIME 을 거부하고, 이름만 이미지인 글은 글로 읽는다.
fn sniff_image(path: &Path, file: &mut fs::File) -> io::Result<Option<ImageKind>> {
    let extension = path.extension().and_then(|extension| extension.to_str());
    // svg/bmp are intentionally NOT image content: MCP image blocks reach models that
    // accept png/jpeg/gif/webp only, and an svg source must stay readable as text.
    let is_named = extension.is_some_and(|extension| {
        ["png", "jpg", "jpeg", "gif", "webp"]
            .iter()
            .any(|known| extension.eq_ignore_ascii_case(known))
    });
    if !is_named {
        return Ok(None);
    }
    let mut head = Vec::new();
    file.take(IMAGE_HEAD_BYTES).read_to_end(&mut head)?;
    Ok(match head.as_slice() {
        [0x89, b'P', b'N', b'G', ..] => Some(ImageKind::Sent("image/png")),
        [0xFF, 0xD8, 0xFF, ..] => Some(ImageKind::Sent("image/jpeg")),
        [b'G', b'I', b'F', b'8', ..] => Some(ImageKind::Sent("image/gif")),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P'] => {
            Some(ImageKind::Sent("image/webp"))
        }
        [_, _, _, _, b'f', b't', b'y', b'p', b'a', b'v', b'i', _] => {
            Some(ImageKind::Converted("avif"))
        }
        [
            _,
            _,
            _,
            _,
            b'f',
            b't',
            b'y',
            b'p',
            b'h',
            b'e',
            b'i' | b'v',
            _,
        ] => Some(ImageKind::Converted("heic")),
        _ => None,
    })
}
fn binary_result(path: &Path, bytes: Vec<u8>) -> RawResult {
    // Binary reads honor the same read cap as text: encode at most read_max_chars base64 chars
    // (cap_bytes is a multiple of 3, so the prefix stays valid base64 without padding).
    let total_bytes = bytes.len();
    let max_chars = read_max_chars();
    let cap_bytes = if max_chars > 0 {
        max_chars / 4 * 3
    } else {
        usize::MAX
    };
    let truncated = total_bytes > cap_bytes;
    let encoded = if truncated {
        general_purpose::STANDARD.encode(&bytes[..cap_bytes])
    } else {
        general_purpose::STANDARD.encode(&bytes)
    };
    let mut structured = json!({
        "path": path.display().to_string(),
        "binary": true,
        "bytes": total_bytes,
        "base64": encoded
    });
    if truncated {
        structured["truncated"] = json!(true);
        structured["returnedBytes"] = json!(cap_bytes);
    }
    RawResult::structured(
        format!("Binary file: {} ({total_bytes} bytes)", path.display()),
        structured,
    )
}
// 3. Window readers -----------------------------------------------------------
// 끝을 지난 offset 의 빈 본문 설명 (bytes 를 글자 수로 읽은 요청이 흔함)
fn describe_past_end(noun: &str, text: &str, offset: usize, length: Option<usize>) -> String {
    if offset == 0 || length == Some(0) || char_byte_index(text, offset) < text.len() {
        return String::new();
    }
    let count = text.chars().count();
    format!("[no text at offset {offset}: the {noun} has {count} characters]")
}
fn slice_chars(text: &str, offset: usize, length: Option<usize>) -> String {
    let start = char_byte_index(text, offset);
    let end = length
        .map(|length| start + char_byte_index(&text[start..], length))
        .unwrap_or(text.len());
    text[start..end].to_string()
}
struct TextWindow {
    content: String,
    // offset 의 글자가 있는 줄 (1부터)
    start_line: usize,
    // 공백으로 바꾼 NUL 수
    nul_count: usize,
    // offset 이 끝을 지났을 때의 파일 글자 수
    whole_chars: Option<usize>,
}
// offset(char 단위)/length 윈도우를 증분 UTF-8 스트리밍으로 읽고 앞쪽 줄을 센다. seek 로
// 건너뛰지 않아 char offset 을 항상 정확히 반영하며, 청크 단위 디코딩이라 전체 파일을
// 메모리에 올리지 않는다. NUL 이 섞인 윈도우가 이진이나 UTF-16 이거나 invalid UTF-8 이면
// None을 반환해 호출부가 전체 읽기 폴백(binary 판정)으로 넘어가게 한다.
fn read_text_window(
    file: &mut fs::File,
    offset: usize,
    length: Option<usize>,
) -> Option<TextWindow> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut window = TextWindow {
        content: String::new(),
        start_line: 1,
        nul_count: 0,
        whole_chars: None,
    };
    let mut skip = offset;
    let mut take = length.unwrap_or(usize::MAX);
    let mut chunk = vec![0u8; WINDOW_CHUNK_BYTES];
    // 청크 끝에서 잘려 다음 청크 앞에 남긴 바이트 수
    let mut held = 0usize;
    // 청크 앞까지의 바이트 수와 파일의 첫 NUL 위치
    let mut passed = 0u64;
    let mut first_nul = None;
    while take > 0 {
        // 1. 온전한 글자까지의 판독
        let read = file.read(&mut chunk[held..]).ok()?;
        if read == 0 {
            break;
        }
        let filled = held + read;
        let text = match std::str::from_utf8(&chunk[..filled]) {
            Ok(text) => text,
            Err(error) if error.error_len().is_none() => {
                std::str::from_utf8(&chunk[..error.valid_up_to()]).ok()?
            }
            Err(_) => return None,
        };

        // 2. 건너뛸 글자의 줄 수, 창에 담을 글자
        let (start, skipped) = split_at_char(text, skip);
        skip -= skipped;
        window.start_line += memchr::memchr_iter(b'\n', &text.as_bytes()[..start]).count();
        let (end, taken) = split_at_char(&text[start..], take);
        take -= taken;
        window.content.push_str(&text[start..start + end]);
        let valid = text.len();
        if first_nul.is_none() {
            first_nul = memchr::memchr(0, text.as_bytes()).map(|index| passed + index as u64);
        }
        passed += valid as u64;
        chunk.copy_within(valid..filled, 0);
        held = filled - valid;
    }
    // 파일 끝에서 잘린 글자
    if take > 0 && held > 0 {
        return None;
    }

    // 3. 끝을 지난 offset 의 파일 글자 수
    if window.content.is_empty() && offset > 0 && length != Some(0) {
        window.whole_chars = Some(offset - skip);
    }

    // 4. 글 속의 NUL 구간 (글자 수를 지키도록 하나씩 공백)
    window.nul_count = memchr::memchr_iter(0, window.content.as_bytes()).count();
    let is_judged = window.nul_count > 0 || window.whole_chars.is_some();
    if let Some(nul_at) = first_nul.filter(|_| is_judged) {
        let verdict = sniff_nul_at(file, nul_at).ok()?;
        if !matches!(verdict, Some(NulText::Gaps)) {
            return None;
        }
        window.content = window.content.replace('\0', " ");
    }
    Some(window)
}
// 앞에서 count 글자까지의 바이트 위치와 실제 글자 수
fn split_at_char(text: &str, count: usize) -> (usize, usize) {
    if text.is_ascii() || count >= text.len() {
        let end = count.min(text.len());
        let chars = if text.is_ascii() {
            end
        } else {
            text.chars().count()
        };
        return (end, chars);
    }
    let end = char_byte_index(text, count);
    let chars = if end < text.len() {
        count
    } else {
        text.chars().count()
    };
    (end, chars)
}
fn read_ascii_slice(
    file: &mut fs::File,
    path: &Path,
    offset: usize,
    length: Option<usize>,
    file_size: u64,
) -> Result<SliceRead, String> {
    // offset 으로 seek 해 [offset, offset+length) 윈도우만 읽는다: 대형 파일 슬라이스가 앞부분을
    // 순차로 훑지 않아 O(offset+length) 가 아니라 O(length) 가 된다.
    // - byte_size 는 caller 의 stat(file_size)로 대체하므로 전체 파일 스캔이 불필요
    // - 윈도우에 null/비ASCII 가 있으면 NonAscii 를 반환해 전체 읽기 폴백(이진/char offset)에 맡김
    // - 호출자 핸들 재사용: 절대 위치 seek 로 이전 읽기 위치와 무관
    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
    let mut buffer = [0u8; 64 * 1024];
    let mut content = String::with_capacity(length.unwrap_or(0).min(1024 * 1024));
    let mut produced = 0usize;

    loop {
        // 남은 윈도우 크기만큼만 읽는다(length 미지정이면 offset 이후 EOF 까지).
        let to_read = match length {
            Some(want) => {
                let remaining = want.saturating_sub(produced);
                if remaining == 0 {
                    break;
                }
                remaining.min(buffer.len())
            }
            None => buffer.len(),
        };
        let read = file
            .read(&mut buffer[..to_read])
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        // 윈도우에 null 또는 비ASCII 가 있으면 fast 경로를 포기하고 폴백에 맡긴다.
        if chunk.iter().any(|byte| *byte == 0 || *byte >= 0x80) {
            return Ok(SliceRead::NonAscii);
        }
        // 윈도우가 순수 ASCII(전 바이트 < 0x80)이므로 UTF-8 은 항상 유효하다.
        if let Ok(text) = std::str::from_utf8(chunk) {
            content.push_str(text);
        }
        produced += read;
    }
    let line_count = window_line_count(&content);
    Ok(SliceRead::Text {
        content,
        line_count,
        byte_size: file_size,
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::fs::make_temp_dir;
    use crate::tools::web::two_page_pdf;
    use encoding_rs::EUC_KR;

    // magick 으로 시험 그림 생성 (magick 미설치 시 false)
    fn write_picture(args: &str, path: &std::path::Path) -> bool {
        std::process::Command::new("magick")
            .args(args.split_whitespace())
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    }
    // 이미지 항목의 전송 바이트
    fn decode_image(result: &RawResult) -> Vec<u8> {
        general_purpose::STANDARD
            .decode(result.content[0]["data"].as_str().unwrap())
            .unwrap()
    }
    // 10 MB 로 적은 WebP 전송 이미지의 배치 항목
    fn create_copy_item(path: &std::path::Path, mark: &str, value: Value) -> BatchItem {
        let mut structured = json!({
            "path": path.display().to_string(),
            "bytes": 10_000_000,
            "mimeType": "image/webp",
            "sourceBytes": 123
        });
        structured[mark] = value;
        BatchItem {
            index: 1,
            summary: String::new(),
            input: None,
            result: RawResult {
                content: vec![json!({ "type": "image", "data": "" })],
                structured: Some(structured),
                is_error: false,
                meta: Map::new(),
            },
        }
    }

    #[test]
    fn char_offset_after_leading_non_ascii_returns_correct_window() {
        // "가나다" 는 9바이트/3글자. offset=9(char)가 byte offset 로 오독되면 "가나다" 직후인
        // "AB"가 반환된다(회귀). 정확한 char offset 처리라면 9번째 문자인 "G"부터 반환된다.
        let dir = make_temp_dir("rust-fs-mcp-char-offset");
        let path = dir.join("probe.txt");
        std::fs::write(&path, "가나다ABCDEFGH").unwrap();
        let result = read_item(
            &json!({ "path": path.display().to_string(), "offset": 9, "length": 2 }),
            false,
        );
        assert!(!result.is_error, "{result:?}");
        assert!(
            result.content[0]["text"].as_str().unwrap().ends_with("GH"),
            "{result:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn non_ascii_offset_read_does_not_require_whole_file_ascii() {
        // non-ASCII 파일의 offset/length 읽기가 여전히 올바른 윈도우를 반환하는지 확인
        // (전체 fs::read 폴백이 아니라 args_ref 스트리밍 경로를 통과하는 케이스).
        let dir = make_temp_dir("rust-fs-mcp-non-ascii-window");
        let path = dir.join("probe.txt");
        std::fs::write(&path, "한글로 시작하는 파일입니다.\n둘째 줄입니다.\n").unwrap();
        let result = read_item(
            &json!({ "path": path.display().to_string(), "offset": 0, "length": 5 }),
            false,
        );
        assert!(!result.is_error, "{result:?}");
        assert!(
            result.content[0]["text"]
                .as_str()
                .unwrap()
                .ends_with("한글로 시"),
            "{result:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn offset_length_read_reports_window_line_count_not_whole_file() {
        // offset/length 페이징 읽기의 lineCount 는 반환된 윈도우 기준(전체 파일 기준 아님).
        // 파일은 5줄이지만 요청 윈도우("b\nc\n")는 2줄이어야 한다.
        let dir = make_temp_dir("rust-fs-mcp-window-line-count");
        let path = dir.join("probe.txt");
        std::fs::write(&path, "a\nb\nc\nd\ne\n").unwrap();
        let result = read_item(
            &json!({ "path": path.display().to_string(), "offset": 2, "length": 4 }),
            false,
        );
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.structured.as_ref().unwrap()["lineCount"], 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn svg_reads_as_text_not_image() {
        let dir = make_temp_dir("rust-fs-mcp-svg-text");
        let path = dir.join("icon.svg");
        std::fs::write(&path, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap();
        let result = read_item(&json!({ "path": path.display().to_string() }), false);
        assert!(!result.is_error, "{result:?}");
        assert_eq!(result.content[0]["type"], "text");
        assert!(result.content[0]["text"].as_str().unwrap().contains("<svg"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn large_ascii_read_returns_full_body_without_truncation() {
        let dir = make_temp_dir("rust-fs-mcp-large-read");
        let path = dir.join("big.log");
        // 100 bytes per line * 3000 lines = 300KB; read_max_chars() is disabled (0), so a
        // whole-file read must come back untruncated regardless of size.
        let line = "x".repeat(99);
        let mut body = String::with_capacity(300_000);
        for _ in 0..3000 {
            body.push_str(&line);
            body.push('\n');
        }
        std::fs::write(&path, &body).unwrap();
        let result = read_item(&json!({ "path": path.display().to_string() }), false);
        assert!(!result.is_error, "{result:?}");
        let structured = result.structured.unwrap();
        assert_eq!(structured["bytes"], 300_000u64);
        assert_eq!(structured["lineCount"], 3000);
        assert!(structured.get("truncated").is_none());
        let text = result.content[0]["text"].as_str().unwrap();
        assert_eq!(text.matches(&line).count(), 3000);
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn missing_file_names_the_closest_entries() {
        let dir = make_temp_dir("rust-fs-mcp-read-missing");
        std::fs::write(dir.join("report-final.md"), "x").unwrap();
        let missing = dir.join("report.md").display().to_string();
        let result = read_item(&json!({ "path": missing }), false);
        assert!(result.is_error);
        assert_eq!(
            result.content[0]["text"],
            format!(
                "Error: Path does not exist: {missing}; nearest existing folder: {}; closest entries: report-final.md",
                dir.display()
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn read_honors_item_level_allow_missing() {
        let missing = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("rust-fs-mcp-missing-probe.txt");
        let result = handle_read_whole_files(&json!({
            "items": [{ "path": missing.display().to_string(), "allowMissing": true }]
        }));
        assert!(!result.is_error, "{result:?}");
    }
    #[test]
    fn reads_http_url() {
        let (url, server) = crate::core::web::serve_loopback_http(0, |_| {
            "HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello".to_string()
        });

        // isUrl 항목 경로 (SSRF guard 포함)
        let result = handle_read_whole_files(&json!({ "items": [{ "path": url, "isUrl": true }] }));
        server.join().unwrap();
        assert!(!result.is_error, "{result:?}");
        let text = serde_json::to_string(&result.content).unwrap();
        assert!(text.contains("hello"), "{text}");
    }
    #[test]
    fn url_reads_without_text_are_errors_with_a_next_step() {
        let long_page = format!(
            "<html><body><p>No such page</p>{}</body></html>",
            "x".repeat(900)
        );
        let blank_pdf = two_page_pdf("", "");
        let pdf_size = format!(
            "is a PDF document ({} bytes, application/pdf)",
            blank_pdf.len()
        );
        let cases: [(&str, &str, &str, &[&str]); 7] = [
            (
                "404 Not Found",
                "text/html",
                &long_page,
                &[
                    "HTTP 404 from http://",
                    "\nBody snippet:\nNo such page",
                    "…",
                ],
            ),
            (
                "503 Service Unavailable",
                "text/plain",
                "busy",
                &["HTTP 503", "fetch-page-text", "busy"],
            ),
            (
                "401 Unauthorized",
                "text/plain",
                "",
                &["HTTP 401", "requires authentication"],
            ),
            (
                "500 Internal Server Error",
                "image/png",
                "\u{1}\0\0",
                &["HTTP 500"],
            ),
            (
                "200 OK",
                "application/pdf",
                &blank_pdf,
                &[
                    "HTTP 200",
                    &pdf_size,
                    "save it with download-url-to-file, then open it with read-whole-files (text not read here: ",
                ],
            ),
            (
                "200 OK",
                "application/octet-stream",
                "MZ\0\u{1}\0",
                &["is binary data (5 bytes", "download-url-to-file"],
            ),
            (
                "200 OK",
                "text/html",
                " \n",
                &["HTTP 200", "the body is empty", "fetch-page-text"],
            ),
        ];
        for (status, content_type, body, expected) in cases {
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (url, server) = crate::core::web::serve_loopback_http(0, move |_| response);
            let result = read_item(&json!({ "path": url, "isUrl": true }), false);
            server.join().unwrap();
            let text = result.content[0]["text"].as_str().unwrap();
            assert!(result.is_error, "{status} {content_type}: {text}");
            for part in expected {
                assert!(text.contains(part), "{part:?} is missing in {text}");
            }
            assert!(!text.contains('\0') && text.len() < 1_000, "{text}");
        }
    }
    #[test]
    fn url_pdf_gives_the_text_of_its_pages() {
        let read = |status: &str, extra: Value| {
            let body = two_page_pdf("Alpha", "Beta");
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/pdf\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let (url, server) = crate::core::web::serve_loopback_http(0, move |_| response);
            let mut item = json!({ "path": url, "isUrl": true });
            item.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let result = read_item(&item, false);
            server.join().unwrap();
            let text = result.content[0]["text"].as_str().unwrap().to_string();
            let shown = text.replace(&url, "URL");
            (shown, result.structured.unwrap_or_default())
        };

        let (text, _) = read("404 Not Found", json!({}));
        assert!(text.contains("HTTP 404"), "{text}");
        assert!(!text.contains("Alpha"), "{text}");
        let (text, _) = read("200 OK", json!({ "pages": "2-1" }));
        assert!(text.contains("pages must be"), "{text}");

        let (text, structured) = read("200 OK", json!({}));
        // pdftotext 미설치 시 생략
        if text.contains("pdftotext not found") {
            eprintln!("skip url_pdf_gives_the_text_of_its_pages: {text}");
            return;
        }
        let whole = "--- page 1 ---\nAlpha\n--- page 2 ---\nBeta";
        assert_eq!(text, format!("URL:\n{whole}"));
        assert_eq!(structured["pdf"], true);
        assert_eq!(structured["chars"], whole.len());
        assert_eq!(structured["status"], 200);

        let (text, structured) = read("200 OK", json!({ "pages": "2" }));
        assert_eq!(text, "URL:\n--- page 2 ---\nBeta");
        assert_eq!(structured["pages"], "2");
        let (text, _) = read("200 OK", json!({ "offset": 15, "length": 5 }));
        assert_eq!(text, "URL:\nAlpha");
        let (text, _) = read("200 OK", json!({ "offset": 900 }));
        assert!(text.contains("the file has "), "{text}");
        // 없는 쪽 (pdftotext 버전별 빈 출력이나 오류 종료)
        let (text, _) = read("200 OK", json!({ "pages": "9" }));
        let is_named = ["no text on pages 9-9", "pdftotext failed"]
            .iter()
            .any(|reason| text.contains(&format!("(text not read here: {reason}")));
        assert!(is_named, "{text}");
    }
    #[test]
    fn url_challenge_page_with_200_is_an_error() {
        let (url, server) = crate::core::web::serve_loopback_http(0, |_| {
            let body = "<html><head><title>Just a moment...</title></head><body><script>window._cf_chl_opt={}</script></body></html>";
            format!(
                "HTTP/1.1 200 OK\r\nServer: cloudflare\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
        });
        let result = read_item(&json!({ "path": url, "isUrl": true }), false);
        server.join().unwrap();
        let text = result.content[0]["text"].as_str().unwrap();
        assert!(result.is_error, "{text}");
        assert!(
            text.contains("Blocked by: ") && text.contains("fetch-page-text"),
            "{text}"
        );
    }
    #[test]
    fn offset_past_the_end_says_how_long_the_file_is() {
        let dir = make_temp_dir("rust-fs-mcp-read-past-end");
        let path = dir.join("probe.txt");
        let shown = |item: Value| {
            let read = read_item(&item, false);
            read.content[0]["text"].as_str().unwrap().to_string()
        };
        let display = path.display().to_string();
        let euc = encoding_rs::EUC_KR.encode("한글\n").0.into_owned();
        // 바이트 수는 9, 글자 수는 3
        for (bytes, count) in [("한글\n".as_bytes().to_vec(), 3), (euc, 3)] {
            std::fs::write(&path, bytes).unwrap();
            assert_eq!(
                shown(json!({ "path": display, "offset": 7, "length": 5 })),
                format!("{display}:\n[no text at offset 7: the file has {count} characters]")
            );
            assert_eq!(
                shown(json!({ "path": display, "offset": 2 })),
                format!("{display}:\n\n")
            );
            assert_eq!(
                shown(json!({ "path": display, "offset": 7, "length": 0 })),
                format!("{display}:\n")
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn offset_past_the_end_is_answered_while_streaming() {
        let dir = make_temp_dir("rust-fs-mcp-read-past-end-stream");
        let path = dir.join("probe.txt");
        let text = "가나다 abc\n".repeat(20_000);
        std::fs::write(&path, &text).unwrap();
        // None 이면 호출부가 파일 전체를 읽는다
        let mut file = fs::File::open(&path).unwrap();
        assert!(read_text_window(&mut file, 900_000, None).is_some());
        let display = path.display().to_string();
        for offset in [160_000, 900_000] {
            let read = read_item(&json!({ "path": display, "offset": offset }), false);
            assert_eq!(
                read.content[0]["text"],
                format!("{display}:\n[no text at offset {offset}: the file has 160000 characters]")
            );
            assert_eq!(read.structured.as_ref().unwrap()["startLine"], 20_001);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn nul_gaps_in_text_read_as_spaces() {
        let dir = make_temp_dir("rust-fs-mcp-read-nul-gap");
        let path = dir.join("probe.log");
        let display = path.display().to_string();
        let gap = "\0".repeat(900);
        let (rows, last) = ("한글 줄\n".repeat(20_000), "끝 줄\n마지막\n");
        let source = format!("{rows}{gap}{last}");
        let shown = source.replace('\0', " ");
        // EUC-KR 은 글자 중간에서 끊긴 구간
        let [rows_euc, last_euc] = [rows.as_str(), last].map(|text| EUC_KR.encode(text).0);
        let cut = [&rows_euc, &b"\xC7"[..], gap.as_bytes(), &last_euc].concat();
        let shown_cut = format!("{rows}\u{FFFD}{}{last}", " ".repeat(900));
        for (bytes, shown, label) in [
            (source.into_bytes(), shown, None),
            (cut, shown_cut, Some("EUC-KR")),
        ] {
            std::fs::write(&path, bytes).unwrap();
            let total = shown.chars().count();
            // 구간 앞, 구간 속, 구간 뒤, 끝을 지난 위치
            for (offset, length) in [
                (0, None),
                (3, Some(9)),
                (99_990, Some(400)),
                (100_100, Some(20)),
                (100_904, None),
                (total, None),
            ] {
                let mut item = json!({ "path": display, "offset": offset });
                if let Some(length) = length {
                    item["length"] = json!(length);
                }
                let read = read_item(&item, false);
                let window: String = shown
                    .chars()
                    .skip(offset)
                    .take(length.unwrap_or(usize::MAX))
                    .collect();
                let nuls = (100_000..100_900)
                    .map(|at| at + usize::from(label.is_some()))
                    .filter(|at| (offset..offset + window.chars().count()).contains(at))
                    .count();
                let expected = if offset == total {
                    format!("[no text at offset {offset}: the file has {total} characters]")
                } else {
                    window
                };
                let text = read.content[0]["text"].as_str().unwrap();
                assert!(
                    text == format!("{display}:\n{expected}"),
                    "{offset} {label:?}"
                );
                let fields = read.structured.as_ref().unwrap();
                let counted = fields.get("nulBytesShownAsSpaces").and_then(Value::as_u64);
                assert_eq!(counted, (nuls > 0).then_some(nuls as u64), "{offset}");
                assert_eq!(fields.get("encoding").and_then(Value::as_str), label);
                if offset > 0 {
                    let line = shown.chars().take(offset).filter(|ch| *ch == '\n').count() + 1;
                    assert_eq!(fields["startLine"], line);
                }
            }
        }

        // 구간이 아닌 NUL 은 이진 그대로
        std::fs::write(&path, b"\0a\0\x01\0\x02b\0".repeat(50)).unwrap();
        for item in [
            json!({ "path": display }),
            json!({ "path": display, "offset": 1 }),
            json!({ "path": display, "offset": 9_000 }),
        ] {
            let read = read_item(&item, false);
            let text = read.content[0]["text"].as_str().unwrap();
            assert!(text.starts_with("Binary file: "), "{text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn windows_name_the_line_they_start_on() {
        let dir = make_temp_dir("rust-fs-mcp-read-start-line");
        let path = dir.join("probe.txt");
        let display = path.display().to_string();
        // 판독 단위(64 KiB) 경계에 걸치는 3바이트 글자
        for text in [
            "가나다\n".repeat(20_000),
            "abc\n".repeat(20_000),
            format!("a{}", "한\n".repeat(40_000)),
        ] {
            std::fs::write(&path, &text).unwrap();
            for offset in [1usize, 3, 4, 65_535, 70_001] {
                let expected: String = text.chars().skip(offset).take(9).collect();
                let line = text.chars().take(offset).filter(|ch| *ch == '\n').count() + 1;
                let read = read_item(
                    &json!({ "path": display, "offset": offset, "length": 9 }),
                    false,
                );
                let shown = read.content[0]["text"].as_str().unwrap();
                assert_eq!(shown, format!("{display}:\n{expected}"), "{offset}");
                assert_eq!(read.structured.as_ref().unwrap()["startLine"], line);
            }
            let rest = read_item(&json!({ "path": display, "offset": 5 }), false);
            let expected: String = text.chars().skip(5).collect();
            assert!(
                rest.content[0]["text"]
                    .as_str()
                    .unwrap()
                    .ends_with(&expected)
            );
        }
        let euc = encoding_rs::EUC_KR.encode("한글\n둘\n").0.into_owned();
        std::fs::write(&path, euc).unwrap();
        let read = read_item(&json!({ "path": display, "offset": 3 }), false);
        assert_eq!(read.structured.as_ref().unwrap()["startLine"], 2);
        let whole = read_item(&json!({ "path": display }), false);
        assert!(
            whole
                .structured
                .as_ref()
                .unwrap()
                .get("startLine")
                .is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn large_images_shrink_together_until_they_fit() {
        // 1. 큰 JPEG 세 장
        let dir = make_temp_dir("rust-fs-mcp-image-budget");
        let mut paths = Vec::new();
        for size in [1150, 1200, 1250] {
            let path = dir.join(format!("{size}.jpg"));
            let args = format!("-size {size}x{size} xc:orange -seed 7 +noise Random -quality 100");
            if write_picture(&args, &path) {
                paths.push(path.display().to_string());
            }
        }
        // magick 미설치 시 생략
        if paths.len() < 3 {
            eprintln!("skip large_images_shrink_together_until_they_fit: magick not available");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let mut results = run_batch_parallel(
            &paths
                .iter()
                .map(|path| json!({ "path": path }))
                .collect::<Vec<_>>(),
            READ_PLAN,
            |item| read_item(item, false),
        );
        let field =
            |item: &BatchItem, key: &str| item.result.structured.as_ref().unwrap()[key].clone();
        let sum = |results: &[BatchItem]| -> u64 {
            results
                .iter()
                .map(|item| field(item, "bytes").as_u64().unwrap())
                .sum()
        };
        assert!(sum(&results) > IMAGE_CALL_MAX_BYTES as u64);
        fit_image_budget(&mut results);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(sum(&results) <= IMAGE_CALL_MAX_BYTES as u64);
        for (item, path) in results.iter().zip(&paths) {
            assert_eq!(field(item, "path"), json!(path));
            let block = &item.result.content[0];
            assert_eq!(block["mimeType"], field(item, "mimeType"));
            let sent = general_purpose::STANDARD
                .decode(block["data"].as_str().unwrap())
                .unwrap();
            assert_eq!(json!(sent.len()), field(item, "bytes"));
        }
        // 가장 큰 이미지부터
        assert_eq!(field(&results[2], "mimeType"), "image/webp");
    }
    #[test]
    fn image_blocks_follow_the_bytes_not_the_name() {
        let dir = make_temp_dir("rust-fs-mcp-image-bytes");
        let path = dir.join("shot.png");
        let read = |bytes: &[u8]| {
            std::fs::write(&path, bytes).unwrap();
            read_item(&json!({ "path": path.display().to_string() }), false)
        };
        for (bytes, mime_type) in [
            (&b"\x89PNG\r\n\x1A\n\0\0\0\rIHDR"[..], "image/png"),
            (b"\xFF\xD8\xFF\xE0\0\x10JFIF", "image/jpeg"),
            (b"GIF89a\x01\0\x01\0", "image/gif"),
            (b"RIFF\x04\0\0\0WEBPVP8 ", "image/webp"),
        ] {
            let image = read(bytes);
            assert_eq!(image.content[0]["type"], "image");
            assert_eq!(image.content[0]["mimeType"], mime_type);
        }
        // 그림이 아닌 내용은 글이나 바이너리로
        for (bytes, shown) in [
            (&b""[..], ":\n"),
            (b"<html>404</html>", ":\n<html>404</html>"),
            (b"\0\x01\x02", "Binary file: "),
        ] {
            let other = read(bytes);
            let text = other.content[0]["text"].as_str().unwrap();
            assert!(text.contains(shown), "{other:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 1. 사진 그림의 손실 사본 ------------------------------------------------
    #[test]
    fn photographic_pictures_go_out_as_a_lossy_copy() {
        // 1. 잡음 PNG 두 장(알파, 2000px 초과)과 무손실 WebP
        let dir = make_temp_dir("rust-fs-mcp-image-lossy");
        let noise = "-size 900x600 xc:gray -seed 7 +noise Random -depth 8";
        let sheet = "-seed 7 -size 2400x1600 plasma:fractal -depth 8";
        let is_made = write_picture(noise, &dir.join("photo.png"))
            && write_picture(
                &format!("{noise} -define webp:lossless=true"),
                &dir.join("photo.webp"),
            )
            && write_picture(
                &format!("{noise} -alpha set -channel A -evaluate set 50%"),
                &dir.join("alpha.png"),
            )
            && write_picture(sheet, &dir.join("sheet.png"));
        if !is_made {
            eprintln!("skip photographic_pictures_go_out_as_a_lossy_copy: magick not available");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        // 2. 픽셀 크기와 알파를 지킨 quality 90 사본, 원본은 그대로
        for (name, shown) in [
            ("photo.png", "900x600 WEBP False"),
            ("photo.webp", "900x600 WEBP False"),
            ("alpha.png", "900x600 WEBP True"),
            ("sheet.png", "2400x1600 WEBP False"),
        ] {
            let path = dir.join(name);
            let source = std::fs::read(&path).unwrap();
            let read = read_item(&json!({ "path": path.display().to_string() }), false);
            let sent = decode_image(&read);
            let structured = read.structured.as_ref().unwrap();
            assert_eq!(structured["lossyFrom"], json!(source.len()), "{name}");
            assert_eq!(structured["mimeType"], "image/webp");
            assert!(sent.len() < source.len());
            assert_eq!(std::fs::read(&path).unwrap(), source);
            let copy = dir.join("copy.webp");
            std::fs::write(&copy, sent).unwrap();
            let identified = std::process::Command::new("magick")
                .args(["identify", "-format", "%wx%h %m %A"])
                .arg(&copy)
                .output()
                .unwrap();
            let identified = String::from_utf8_lossy(&identified.stdout).replace("Blend", "True");
            assert_eq!(identified.replace("Undefined", "False"), shown, "{name}");
        }

        // 3. 항목 줄의 손실 사본 표시
        let path = dir.join("photo.png");
        let source_bytes = std::fs::metadata(&path).unwrap().len();
        let reply = handle_read_whole_files(&json!({ "paths": [path.display().to_string()] }));
        let text = reply.content[0]["text"].as_str().unwrap();
        let note = format!(" bytes, lossy copy of {source_bytes} bytes)");
        assert!(text.contains(&note), "{text}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 2. 글 그림의 무손실 전송 ------------------------------------------------
    #[test]
    fn flat_pictures_stay_lossless() {
        // 1. 흰 바탕에 흑백 점무늬를 얹은 PNG 와 그 무손실 WebP (300 KB 초과, 낮은 밀도)
        let dir = make_temp_dir("rust-fs-mcp-image-flat");
        let png = dir.join("shot.png");
        let webp = dir.join("shot.webp");
        let canvas = "-size 2560x1600 xc:white ( -size 1800x1500 xc:gray -seed 7 +noise Random -monochrome ) -composite -depth 8";
        let is_made = write_picture(&format!("{canvas} -define png:color-type=2"), &png)
            && write_picture(&format!("{canvas} -define webp:lossless=true"), &webp);
        if !is_made {
            eprintln!("skip flat_pictures_stay_lossless: magick not available");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        assert!(std::fs::metadata(&png).unwrap().len() > 300_000);
        assert!(std::fs::metadata(&webp).unwrap().len() > 300_000);

        // 2. PNG 는 같은 픽셀의 무손실 WebP 사본
        let read = read_item(&json!({ "path": png.display().to_string() }), false);
        let structured = read.structured.as_ref().unwrap();
        assert_eq!(structured["reencodedFrom"], "png");
        assert!(structured["lossyFrom"].is_null());
        let copy = dir.join("copy.webp");
        std::fs::write(&copy, decode_image(&read)).unwrap();
        let compared = std::process::Command::new("magick")
            .args(["compare", "-metric", "AE"])
            .args([&png, &copy])
            .arg("null:")
            .output()
            .unwrap();
        assert!(compared.status.success(), "{compared:?}");

        // 3. 무손실 WebP 는 원본 그대로
        let read = read_item(&json!({ "path": webp.display().to_string() }), false);
        assert_eq!(decode_image(&read), std::fs::read(&webp).unwrap());
        assert!(read.structured.as_ref().unwrap()["lossyFrom"].is_null());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 3. 손실·애니메이션 형식의 원본 전송 -------------------------------------
    #[test]
    fn lossy_and_animated_pictures_go_out_unchanged() {
        let dir = make_temp_dir("rust-fs-mcp-image-asis");
        let noise = "-size 900x900 xc:gray -seed 7 +noise Random -depth 8";
        for (name, args) in [
            ("photo.jpg", format!("{noise} -quality 100")),
            (
                "photo.webp",
                format!("{noise} -quality 100 -define webp:lossless=false"),
            ),
            (
                "moving.webp",
                format!("{noise} ( +clone -negate ) -define webp:lossless=true"),
            ),
            ("photo.gif", noise.to_string()),
        ] {
            let path = dir.join(name);
            if !write_picture(&args, &path) {
                eprintln!(
                    "skip lossy_and_animated_pictures_go_out_unchanged: magick not available"
                );
                break;
            }
            let source = std::fs::read(&path).unwrap();
            assert!(source.len() > 300_000, "{name}");
            let read = read_item(&json!({ "path": path.display().to_string() }), false);
            assert_eq!(decode_image(&read), source, "{name}");
            assert!(read.structured.as_ref().unwrap()["lossyFrom"].is_null());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
    // 4. 손실 사본과 무손실 사본의 합계 축소 ----------------------------------
    #[test]
    fn image_budget_shrinks_lossless_copies_only() {
        let dir = make_temp_dir("rust-fs-mcp-image-copies");
        let path = dir.join("shot.png");
        if !write_picture("-size 64x64 xc:orange", &path) {
            eprintln!("skip image_budget_shrinks_lossless_copies_only: magick not available");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }
        let mut results = vec![
            create_copy_item(&path, "lossyFrom", json!(20_000_000)),
            create_copy_item(&path, "reencodedFrom", json!("png")),
        ];
        fit_image_budget(&mut results);
        std::fs::remove_dir_all(&dir).unwrap();
        let lossy = results[0].result.structured.as_ref().unwrap();
        let lossless = results[1].result.structured.as_ref().unwrap();
        assert_eq!(lossy["bytes"], 10_000_000);
        assert_eq!(lossless["downscaledFrom"], 123);
    }
}

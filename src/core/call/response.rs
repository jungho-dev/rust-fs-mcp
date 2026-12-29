//! response.rs
//! core::call::response
//!
//! Normalizes a RawResult into the public MCP envelope (content / structuredContent / _meta / isError).
//! Output is bounded to max_output_bytes() so a result stays under the client MCP output-token cap;
//! duration measurement runs on the same path.
//! compress = "lossless" (config.toml) sends the body as one plain text block without structuredContent.
//! An unset compress and the output budget fall back to the detected MCP host policy (core::client).
//!

use crate::core::client::{ClientHost, current_client_host};
use crate::core::settings::{CompressMode, settings};
use serde_json::{Map, Value, json};
use std::env;
use std::sync::OnceLock;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct RawResult {
    pub content: Vec<Value>,
    pub structured: Option<Value>,
    pub is_error: bool,
    pub meta: Map<String, Value>,
}
impl RawResult {
    // 1. Text result ----------------------------------------------------------------------------
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![text_content(text.into())],
            structured: None,
            is_error: false,
            meta: Map::new(),
        }
    }
    // 2. Structured result ---------------------------------------------------------------------
    pub fn structured(text: impl Into<String>, structured: Value) -> Self {
        Self {
            content: vec![text_content(text.into())],
            structured: Some(structured),
            is_error: false,
            meta: Map::new(),
        }
    }
    // 3. Error result --------------------------------------------------------------------------
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![text_content(format!("Error: {}", message.into()))],
            structured: None,
            is_error: true,
            meta: Map::new(),
        }
    }
}
// 4. Text content --------------------------------------------------------------------------
pub fn text_content(text: String) -> Value {
    json!({
      "type": "text",
      "text": text
    })
}
// 5. Normalize tool result -----------------------------------------------------------------
pub fn compact_enabled() -> bool {
    true
}
pub fn normalize_tool_result(tool_name: &str, result: RawResult, duration: Duration) -> Value {
    let host = current_client_host();
    let mode = effective_compress(host);
    let budget = whole_reply_budget(host, mode, host_output_bytes(host), &[&result], 0);
    normalize_within(tool_name, result, duration, budget, mode)
}
pub(crate) fn normalize_within(
    tool_name: &str,
    mut result: RawResult,
    duration: Duration,
    budget: usize,
    mode: CompressMode,
) -> Value {
    drop_text_fields(tool_name, &mut result, mode);
    enforce_output_budget(tool_name, &mut result, budget, mode);
    match mode {
        CompressMode::Off => build_envelope(tool_name, result, duration),
        CompressMode::Lossless => build_text_envelope(tool_name, result, duration),
    }
}
fn build_envelope(tool_name: &str, result: RawResult, duration: Duration) -> Value {
    let is_error = result.is_error;
    // 비텍스트 블록은 최상위 content 전용 (structuredContent base64 중복 방지)
    let (media_blocks, text_blocks): (Vec<Value>, Vec<Value>) = result
        .content
        .into_iter()
        .partition(|block| block.get("type").and_then(Value::as_str) != Some("text"));
    let content = normalize_content(text_blocks);
    let status = if is_error { "error" } else { "success" };
    let duration_ms = duration.as_millis() as u64;
    let compact = true;
    // The combined text feeds only error messages and the full-mode data.text copy, so the
    // compact success path skips re-joining (and re-allocating) the whole body.
    let text = if is_error || !compact {
        combined_text(&content)
    } else {
        String::new()
    };
    let structured = result.structured.unwrap_or(Value::Null);
    let has_structured = !structured.is_null();
    let error = if is_error {
        json!({ "message": text })
    } else {
        Value::Null
    };
    let error_message = if is_error {
        Value::String(text.clone())
    } else {
        Value::Null
    };
    let mut data = json!({
      "content": content,
      "structuredContent": structured
    });
    if !compact {
        data["text"] = Value::String(text.clone());
    }
    // Compact keeps {data, durationMs} (+error only on failure); error:null, schemaVersion,
    // status, and toolName re-state what the caller and isError already convey on every call.
    let standard = if compact {
        let mut map = Map::new();
        map.insert("data".to_string(), data);
        map.insert("durationMs".to_string(), json!(duration_ms));
        if is_error {
            map.insert("error".to_string(), error);
        }
        Value::Object(map)
    } else {
        json!({
          "data": data,
          "durationMs": duration_ms,
          "error": error,
          "schemaVersion": 1,
          "status": status,
          "toolName": tool_name
        })
    };
    let output_truncated = result
        .meta
        .get("outputTruncated")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let display = create_display_text(tool_name, status, &standard, duration_ms, output_truncated);
    // 오류 사유 동봉 (클라이언트 노출용)
    let display = if is_error {
        format!("{display}\n{text}")
    } else {
        display
    };
    let mut fs_meta = Map::new();
    let mut content_types = vec!["text"];
    for block in &media_blocks {
        let kind = block["type"].as_str().unwrap_or("unknown");
        if !content_types.contains(&kind) {
            content_types.push(kind);
        }
    }
    fs_meta.insert("contentTypes".to_string(), json!(content_types));
    fs_meta.insert("durationMs".to_string(), json!(duration_ms));
    fs_meta.insert("errorMessage".to_string(), error_message);
    fs_meta.insert(
        "hasStructuredContent".to_string(),
        Value::Bool(has_structured),
    );
    fs_meta.insert("schemaVersion".to_string(), json!(1));
    fs_meta.insert("status".to_string(), json!(status));
    fs_meta.insert("toolName".to_string(), json!(tool_name));
    fs_meta.extend(result.meta);
    let meta = json!({ "fsMcpResult": fs_meta });
    let mut out = Map::new();
    let mut top_content = vec![text_content(display)];
    top_content.extend(media_blocks);
    out.insert("content".to_string(), Value::Array(top_content));
    out.insert("structuredContent".to_string(), standard);
    out.insert("_meta".to_string(), meta);
    if is_error {
        out.insert("isError".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}
// 5a. Output budget ---------------------------------------------------------------------------
// Re-enabled: results are pre-truncated so a success comes back inline instead of overflowing the
// client MCP output-token cap and being dumped to a file the agent then cannot search. The client
// cap is Claude Code's 25,000-token MAX_MCP_OUTPUT_TOKENS. Token density varies by content: ASCII
// JSON runs ~2.4 bytes/token, but markdown/URL-heavy web bodies run ~1.4 bytes/token, so a
// 34,932-byte fetch-page-text result was rejected while the old 52,000-byte budget (calibrated on ASCII)
// let it through. 30,000 bytes stays under 25,000 tokens even at the observed ~1.4 bytes/token.
pub(crate) const MAX_STANDARD_BYTES: usize = 30_000;
// Guard: keep the budget below the smallest result size observed to breach the client cap
// (a 34,932-byte fetch-page-text result), leaving headroom for the display text and _meta wrapper.
const _: () = assert!(MAX_STANDARD_BYTES < 34_000);
// lossless가 비면 생략하는 results 필드
const EMPTY_ROWS_BYTES: usize = 16;
// resultsDropped 필드
const ROWS_DROPPED_BYTES: usize = 32;
// 구조화 대체 표지 크기
const STUB_BYTES: usize = 64;
// 텍스트 블록 JSON 래퍼
const TEXT_BLOCK_BYTES: usize = 32;
// 절단 대상 최소 본문
const NOTICE_RESERVE_BYTES: usize = 400;
// 도구 힌트 제외 안내문 최대 길이
const NOTICE_BASE_BYTES: usize = 200;
// 커서 안내문 최대 길이
const OFFSET_NOTICE_BYTES: usize = 132;
const LINE_NOTICE_BYTES: usize = 168;
// 줄 경계 스냅 범위
const LINE_SNAP_BYTES: usize = 2_048;
// Serialized-size allowance for the fixed envelope keys wrapping content/structuredContent.
const ENVELOPE_OVERHEAD_BYTES: usize = 512;
// 배치 항목 래퍼 크기 ({index, ok, truncated})
pub(crate) const ITEM_OVERHEAD_BYTES: usize = 64;
// [meta] 표지와 항목 구분자
const META_LABEL_BYTES: usize = 8;
// 오류 본문 복제 횟수
const ERROR_TEXT_COPIES: usize = 4;
const MIN_OUTPUT_BYTES: usize = 4_096;
const MAX_OUTPUT_BYTES: usize = 1_000_000;
// 온전한 응답에만 허용하는 바이트 비율
const WHOLE_REPLY_PERCENT: usize = 125;
// 레거시 바이트 env, 토큰 상한 env
static OUTPUT_ENV: OnceLock<(Option<String>, Option<String>)> = OnceLock::new();

// 5b. Budget configuration ----------------------------------------------------
// config.toml > 레거시 환경 변수 > 토큰 상한 × 1.2 > 호스트 기본값
pub fn max_output_bytes() -> usize {
    host_output_bytes(current_client_host())
}
// 호스트별 예산 (카탈로그는 ClaudeCode 고정)
pub fn host_output_bytes(host: ClientHost) -> usize {
    let (legacy, tokens) = OUTPUT_ENV.get_or_init(|| {
        (
            env::var("RUST_FS_MCP_OUTPUT_BYTES").ok(),
            env::var("MAX_MCP_OUTPUT_TOKENS").ok(),
        )
    });
    resolve_output_budget(
        settings().max_output_bytes,
        legacy.as_deref(),
        tokens.as_deref(),
        host.default_output_bytes(),
    )
}
fn resolve_output_budget(
    configured: Option<usize>,
    legacy: Option<&str>,
    tokens: Option<&str>,
    host_default: Option<usize>,
) -> usize {
    let legacy = legacy.and_then(|text| text.trim().parse::<usize>().ok());
    let scaled = tokens
        .and_then(|text| text.trim().parse::<usize>().ok())
        .map(|count| count.saturating_mul(6) / 5);
    configured
        .or(legacy)
        .or(scaled)
        .or(host_default)
        .map_or(MAX_STANDARD_BYTES, |bytes| {
            bytes.clamp(MIN_OUTPUT_BYTES, MAX_OUTPUT_BYTES)
        })
}
// 글자 수로 재는 Claude Code에서 상한을 조금 넘는 다바이트 응답의 예산
pub(crate) fn whole_reply_budget(
    host: ClientHost,
    mode: CompressMode,
    budget: usize,
    results: &[&RawResult],
    label_bytes: usize,
) -> usize {
    if host != ClientHost::ClaudeCode || mode != CompressMode::Lossless {
        return budget;
    }
    let roomy = budget * WHOLE_REPLY_PERCENT / 100;
    let text_bytes: usize = results
        .iter()
        .map(|result| content_bytes(result, 1, mode, roomy))
        .sum();
    if text_bytes > roomy {
        return budget;
    }
    // 글자 수를 넘는 바이트 (UTF-16 기준)
    let surplus: usize = results
        .iter()
        .flat_map(|result| &result.content)
        .filter_map(|block| block.get("text").and_then(Value::as_str))
        .map(|text| text.len() - text.encode_utf16().count())
        .sum();
    if surplus == 0 {
        return budget;
    }
    let row_bytes: usize = results
        .iter()
        .map(|result| structured_bytes(result, budget, mode))
        .sum();
    let bytes = text_bytes + row_bytes + label_bytes;
    if bytes <= roomy && bytes - surplus <= budget {
        roomy
    } else {
        budget
    }
}
// 5c. Truncation scope --------------------------------------------------------
// 항목 단위만 이어 읽기 커서 산출
#[derive(Clone, Copy)]
pub(crate) enum TruncateScope<'a> {
    Envelope(&'a str),
    Item(&'a str),
}
const TOOL_HINTS: &[(&str, &str)] = &[
    ("read-whole-files", "pass offset/length to read the rest"),
    (
        "read-file-lines",
        "continue with a later start_line or a smaller line_count",
    ),
    (
        "search-file-contents",
        "narrow with filePattern, a deeper path, or a lower maxResults",
    ),
    (
        "show-git-diff",
        "scope with paths[], or start with stat:true or nameOnly:true",
    ),
    (
        "show-git-revision",
        "use stat:true, filePath, or fewer objects",
    ),
    ("show-git-status", "pass includeUntracked:false"),
    (
        "show-folder-tree",
        "lower depth, set maxEntries, or list a subdirectory",
    ),
    (
        "fetch-page-text",
        "pass offset/maxChars to page the rendered text",
    ),
    (
        "convert-html-to-text",
        "use dump:readability or fewer items",
    ),
];
fn truncation_hint(tool: &str) -> &'static str {
    TOOL_HINTS.iter().find(|(name, _)| *name == tool).map_or(
        "request smaller slices or fewer batch items",
        |(_, hint)| hint,
    )
}

fn enforce_output_budget(
    tool_name: &str,
    result: &mut RawResult,
    budget: usize,
    mode: CompressMode,
) {
    let copies = if result.is_error {
        error_text_copies(mode)
    } else {
        1
    };
    let scope = TruncateScope::Envelope(tool_name);
    enforce_payload_budget(result, budget, copies, mode, scope);
}
// 오류 본문 복제 수 (off envelope만 4회)
pub(crate) fn error_text_copies(mode: CompressMode) -> usize {
    match mode {
        CompressMode::Off => ERROR_TEXT_COPIES,
        CompressMode::Lossless => 1,
    }
}
// 호스트별 compress (config.toml 명시값 우선)
pub(crate) fn effective_compress(host: ClientHost) -> CompressMode {
    settings().compress.unwrap_or(host.default_compress())
}
// 예산 비교용 본문 크기
pub(crate) fn content_bytes(
    result: &RawResult,
    copies: usize,
    mode: CompressMode,
    budget: usize,
) -> usize {
    // 예산 초과 본문은 이스케이프 계수 생략
    let bytes: usize = result
        .content
        .iter()
        .map(
            |block| match block.get("text").and_then(Value::as_str).map(str::len) {
                Some(length) if length > budget => length,
                _ => content_item_bytes(block, mode),
            },
        )
        .sum();
    bytes * copies
}
// 전송 본문 sent_limit까지와 겹치는 필드 제외
pub(crate) fn structured_bytes(result: &RawResult, sent_limit: usize, mode: CompressMode) -> usize {
    let structured = result.structured.as_ref();
    if mode == CompressMode::Off {
        return structured.map_or(4, serialized_len);
    }
    let body = result
        .content
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .unwrap_or("");
    let sent = &body[..floor_char_boundary(body, sent_limit)];
    let meta = structured.and_then(|value| summarize_structured(value, sent));
    META_LABEL_BYTES + meta.map_or(0, |line| line.len())
}
// 본문 전송 크기 (lossless는 평문 바이트)
pub(crate) fn wire_len(text: &str, mode: CompressMode) -> usize {
    match mode {
        CompressMode::Off => escaped_len(text),
        CompressMode::Lossless => text.len(),
    }
}
// 예산 내 접두부 끝
pub(crate) fn wire_prefix_end(text: &str, budget: usize, mode: CompressMode) -> usize {
    match mode {
        CompressMode::Off => escaped_prefix_end(text, budget),
        CompressMode::Lossless => floor_char_boundary(text, budget),
    }
}
// Shared envelope budget: rows, then the structured stub, then each text block give way once.
pub(crate) fn enforce_payload_budget(
    result: &mut RawResult,
    budget: usize,
    copies: usize,
    mode: CompressMode,
    scope: TruncateScope<'_>,
) {
    // 버짓 비활성(usize::MAX)이면 측정용 직렬화 자체가 낭비이므로 즉시 반환한다.
    if budget == usize::MAX {
        return;
    }
    let content_bound: usize = result
        .content
        .iter()
        .map(|block| {
            if block.get("type").and_then(Value::as_str) == Some("text") {
                estimate_json_bytes(block) + 1
            } else {
                64
            }
        })
        .sum();
    let structured_bound = result
        .structured
        .as_ref()
        .map(estimate_json_bytes)
        .unwrap_or(4);
    let overhead = match scope {
        _ if mode == CompressMode::Lossless => 0,
        TruncateScope::Envelope(_) => ENVELOPE_OVERHEAD_BYTES,
        TruncateScope::Item(_) => ITEM_OVERHEAD_BYTES,
    };
    if content_bound
        .saturating_mul(copies)
        .saturating_add(structured_bound)
        .saturating_add(overhead)
        <= budget
    {
        return;
    }
    let text_bytes = content_bytes(result, copies, mode, budget);
    let row_room = budget.saturating_sub(overhead + text_bytes);
    let (mut kept_structured, mut truncated) = match fit_structured_rows(result, row_room, mode) {
        Some(fitted) => fitted,
        None => (structured_bytes(result, budget, mode), false),
    };
    if !truncated && text_bytes + kept_structured + overhead <= budget {
        return;
    }
    // 잘린 본문은 읽은 줄 수를 말하지 못함
    if let Some(returned) = result.meta.remove("returned")
        && let Some(fields) = result.structured.as_mut().and_then(Value::as_object_mut)
    {
        fields.insert("returned".to_string(), returned);
        kept_structured = structured_bytes(result, budget, mode);
    }

    // 본문 최소 몫을 막는 구조화 데이터 대체
    let header = result
        .content
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .map(|text| &text[..floor_char_boundary(text, NOTICE_RESERVE_BYTES)])
        .and_then(|head| head.lines().next())
        .unwrap_or("");
    let least_text = text_bytes.min((NOTICE_RESERVE_BYTES + wire_len(header, mode)) * copies);
    let read_field = |key: &str| result.structured.as_ref()?.get(key)?.as_u64();
    let read_offset = read_field("offset").unwrap_or(0);
    // 줄이 있는 본문의 첫 줄 번호
    let first_line = match read_offset {
        0 => read_field("lineCount").map(|_| 1),
        _ => read_field("startLine"),
    };
    let read_start = (read_offset, first_line);
    // 절단 뒤에도 남는 머리글만 중복 판정
    if mode == CompressMode::Lossless && text_bytes + kept_structured + overhead > budget {
        kept_structured = structured_bytes(result, header.len(), mode);
    }
    if kept_structured + overhead + least_text > budget && stub_structured(&mut result.structured) {
        truncated = true;
        kept_structured = STUB_BYTES;
    }

    let text_room = budget.saturating_sub(overhead + kept_structured) / copies;
    if truncate_texts(&mut result.content, text_room, mode, scope, read_start) || truncated {
        result
            .meta
            .insert("outputTruncated".to_string(), Value::Bool(true));
        // lossless에서 늘어나는 바이트는 안내문 여유분이 흡수
        let fields = result.structured.as_mut().and_then(Value::as_object_mut);
        if let Some(flag) = fields.and_then(|fields| fields.get_mut("truncated"))
            && *flag == Value::Bool(false)
        {
            *flag = Value::Bool(true);
        }
    }
}
// 바이트 수만 세는 io::Write sink
// - to_string() 콘텐츠 크기만큼의 매 호출 할당 제거
struct ByteCounter(usize);
impl std::io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn serialized_len(value: &Value) -> usize {
    let mut counter = ByteCounter(0);
    let _ = serde_json::to_writer(&mut counter, value);
    counter.0
}
// Conservative JSON size bound
fn estimate_json_bytes(payload: &Value) -> usize {
    match payload {
        Value::Null => 4,
        Value::Bool(_) => 5,
        Value::Number(_) => 64,
        Value::String(text) => text.len().saturating_mul(6).saturating_add(2),
        Value::Array(entries) => entries.iter().fold(2usize, |bytes, entry| {
            bytes
                .saturating_add(estimate_json_bytes(entry))
                .saturating_add(1)
        }),
        Value::Object(fields) => fields.iter().fold(2usize, |bytes, (key, field)| {
            bytes
                .saturating_add(key.len().saturating_mul(6))
                .saturating_add(4)
                .saturating_add(estimate_json_bytes(field))
        }),
    }
}
// Non-text blocks (images) are exempt: clients meter them separately and a cut base64 body
// would be corrupt rather than shorter, so they only count a fixed wrapper allowance.
fn content_item_bytes(item: &Value, mode: CompressMode) -> usize {
    if item.get("type").and_then(Value::as_str) != Some("text") {
        return 64;
    }
    match mode {
        CompressMode::Off => serialized_len(item) + 1,
        CompressMode::Lossless => item["text"].as_str().map_or(0, str::len) + 1,
    }
}
// 큰 블록부터 한 번씩 절단
fn truncate_texts(
    content: &mut [Value],
    room: usize,
    mode: CompressMode,
    scope: TruncateScope<'_>,
    read_start: (u64, Option<u64>),
) -> bool {
    let (TruncateScope::Envelope(tool) | TruncateScope::Item(tool)) = scope;
    let hint = truncation_hint(tool);
    let block_bytes = match mode {
        CompressMode::Off => TEXT_BLOCK_BYTES,
        CompressMode::Lossless => 1,
    };
    let notice_bytes = match scope {
        TruncateScope::Item("read-whole-files" | "fetch-page-text") => OFFSET_NOTICE_BYTES,
        TruncateScope::Item("read-file-lines") => LINE_NOTICE_BYTES,
        _ => NOTICE_BASE_BYTES + hint.len(),
    };
    let mut sizes: Vec<usize> = content
        .iter()
        .map(
            |block| match block.get("text").and_then(Value::as_str).map(str::len) {
                Some(length) if length > room => length,
                _ => content_item_bytes(block, mode),
            },
        )
        .collect();
    let mut order: Vec<usize> = (0..content.len()).collect();
    order.sort_by_key(|&index| std::cmp::Reverse(sizes[index]));
    let mut truncated = false;
    for index in order {
        let total: usize = sizes.iter().sum();
        if total <= room {
            break;
        }
        // Bodies at or below the notice reserve are not worth cutting.
        let Some(text) = content[index]
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| text.len() > NOTICE_RESERVE_BYTES)
        else {
            continue;
        };
        let target = room
            .saturating_sub(total - sizes[index])
            .saturating_sub(block_bytes + notice_bytes);
        let mut keep = wire_prefix_end(text, target, mode);
        // 짧은 몫의 머리글만 남는 절단 방지
        if let Some(newline) = text[..keep].rfind('\n')
            && keep - newline <= LINE_SNAP_BYTES.min(keep / 2)
        {
            keep = newline + 1;
        }
        let kept = &text[..keep];
        let cursor = match scope {
            TruncateScope::Envelope(_) => None,
            TruncateScope::Item(tool) => continuation_cursor(tool, kept, read_start),
        };
        let total = text.len();
        let notice = match cursor {
            Some(next) => format!("\n[truncated: kept {keep} of {total} bytes; next: {next}]"),
            None => format!(
                "\n[truncated: kept {keep} of {total} body bytes to fit the client output limit; {hint}]"
            ),
        };
        let mut body = String::with_capacity(keep + notice.len());
        body.push_str(kept);
        body.push_str(&notice);
        content[index]["text"] = Value::String(body);
        sizes[index] = content_item_bytes(&content[index], mode);
        truncated = true;
    }
    truncated
}
// 항목 이어 읽기 커서
fn continuation_cursor(
    tool: &str,
    kept: &str,
    (read_offset, first_line): (u64, Option<u64>),
) -> Option<String> {
    match tool {
        "read-whole-files" | "fetch-page-text" => {
            // 경로·URL 헤더 제외
            let header_end = kept.find('\n')? + 1;
            let body = &kept[header_end..];
            let offset = read_offset + body.chars().count() as u64;
            let line = first_line
                .filter(|_| tool == "read-whole-files")
                .map(|first| {
                    let passed = memchr::memchr_iter(b'\n', body.as_bytes()).count() as u64;
                    format!(" or start_line={}", first + passed)
                });
            Some(format!("offset={offset}{}", line.unwrap_or_default()))
        }
        "read-file-lines" => {
            let whole = kept.ends_with('\n');
            let mut lines = kept.trim_end_matches('\n').rsplit('\n');
            let line_number = |line: &str| {
                line.split_once(": ")
                    .and_then(|(number, _)| number.parse::<u64>().ok())
            };
            match line_number(lines.next()?) {
                Some(number) if whole => Some(format!("start_line={}", number + 1)),
                // 잘린 줄은 같은 줄부터 다시 읽도록 안내
                Some(number) => Some(format!(
                    "start_line={number} (line {number} was cut; read it with read-whole-files offset/length)"
                )),
                None => Some(format!("start_line={}", line_number(lines.next()?)? + 1)),
            }
        }
        _ => None,
    }
}
// JSON 바이트별 이스케이프 폭
fn escaped_byte_width(byte: u8) -> usize {
    match byte {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
        0x00..=0x1f => 6,
        _ => 1,
    }
}
fn escaped_len(text: &str) -> usize {
    text.bytes().map(escaped_byte_width).sum()
}
// 예산 내 최장 접두부
fn escaped_prefix_end(text: &str, budget: usize) -> usize {
    let mut used = 0usize;
    for (index, byte) in text.bytes().enumerate() {
        used += escaped_byte_width(byte);
        if used > budget {
            return floor_char_boundary(text, index);
        }
    }
    text.len()
}
// Batch rows are the first part to give way: the head rows that fit stay and resultsDropped
// counts the rest. Returns the new structured size and whether rows were dropped.
fn fit_structured_rows(
    result: &mut RawResult,
    room: usize,
    mode: CompressMode,
) -> Option<(usize, bool)> {
    let mut rows = match result.structured.as_mut()?.get_mut("results") {
        Some(Value::Array(rows)) if !rows.is_empty() => std::mem::take(rows),
        _ => return None,
    };
    let total = rows.len();
    let mut used = structured_bytes(result, usize::MAX, mode) + EMPTY_ROWS_BYTES;
    let mut kept = (0usize, used + ROWS_DROPPED_BYTES);
    let body = result
        .content
        .iter()
        .find_map(|block| block.get("text").and_then(Value::as_str))
        .unwrap_or("");
    let mut measured = 0usize;
    for row in &rows {
        used += 1 + match mode {
            CompressMode::Off => serialized_len(row),
            CompressMode::Lossless => {
                prune_meta_value(row, body).map_or(4, |pruned| serialized_len(&pruned))
            }
        };
        if used > room {
            break;
        }
        measured += 1;
        if used + ROWS_DROPPED_BYTES <= room {
            kept = (measured, used + ROWS_DROPPED_BYTES);
        }
    }
    let root = result.structured.as_mut()?;
    if measured == total {
        root["results"] = Value::Array(rows);
        return Some((used, false));
    }
    rows.truncate(kept.0);
    root["results"] = Value::Array(rows);
    root["resultsDropped"] = json!(total - kept.0);
    Some((kept.1, true))
}
// Last resort for a structured payload that leaves no room for the body: replace it
// with a stub so the response never breaches the client ceiling.
fn stub_structured(structured: &mut Option<Value>) -> bool {
    let Some(root) = structured else {
        return false;
    };
    if root.get("structuredTruncated").is_some() {
        return false;
    }
    let original = serialized_len(root);
    if original <= ENVELOPE_OVERHEAD_BYTES {
        return false;
    }
    *structured = Some(json!({ "structuredTruncated": true, "originalBytes": original }));
    true
}
// str::floor_char_boundary is still unstable; clamp the cut index down to a char boundary.
fn floor_char_boundary(text: &str, index: usize) -> usize {
    if index >= text.len() {
        return text.len();
    }
    let mut boundary = index;
    while boundary > 0 && !text.is_char_boundary(boundary) {
        boundary -= 1;
    }
    boundary
}
// 5d. Lossless envelope -------------------------------------------------------
// Claude Code forwards structuredContent instead of content when both exist, so this mode
// drops structuredContent: the body reaches the model as plain text without JSON escaping,
// and only structured fields the text does not already carry follow as one `[meta]` line.
const META_NOISE_KEYS: &[&str] = &[
    "backend",
    "index",
    "ok",
    "toolName",
    "succeededCount",
    "failedCount",
];
// 본문 중복 시 생략 대상
const META_ECHO_KEYS: &[&str] = &[
    "path",
    "file_path",
    "url",
    "finalUrl",
    "sourceUrl",
    "source",
    "destination",
];
// 꺼짐이면 할 말이 없는 표시
const META_FLAG_KEYS: &[&str] = &["truncated", "limitReached", "timedOut", "readonly"];
// 도구 본문에 이미 있는 필드
const META_TEXT_KEYS: &[(&str, &[&str])] = &[
    ("read-file-lines", &["returned"]),
    ("replace-pattern-in-files", &["replacements", "dryRun"]),
    ("list-processes", &["processes"]),
    (
        "get-path-info",
        &[
            "path",
            "len",
            "isFile",
            "missing",
            "binary",
            "lineCount",
            "crlfLines",
            "lfLines",
            "finalNewline",
            "encoding",
            "sha256",
        ],
    ),
];
// dryRun 첫 줄에만 있는 필드 (실제 편집의 배치 본문은 경로뿐)
const META_PREVIEW_KEYS: &[(&str, &[&str])] = &[
    ("replace-text-block", &["replacements", "dryRun"]),
    (
        "edit-lines-by-number",
        &["action", "start_line", "end_line", "dryRun"],
    ),
];
// 예산 계산 전에 제거
pub(crate) fn drop_text_fields(tool_name: &str, result: &mut RawResult, mode: CompressMode) {
    if mode != CompressMode::Lossless {
        return;
    }
    let Some(fields) = result.structured.as_mut().and_then(Value::as_object_mut) else {
        return;
    };
    // 본문이 잘리면 enforce_payload_budget 이 되돌리는 값
    let returned = fields.get("returned").cloned();
    let previews = fields.get("dryRun") == Some(&Value::Bool(true));
    let tables = [Some(META_TEXT_KEYS), previews.then_some(META_PREVIEW_KEYS)];
    for (name, keys) in tables.into_iter().flatten().flatten() {
        if *name == tool_name {
            fields.retain(|key, _| !keys.contains(&key.as_str()));
        }
    }
    if let Some(returned) = returned
        && !fields.contains_key("returned")
    {
        result.meta.insert("returned".to_string(), returned);
    }
}
fn build_text_envelope(tool_name: &str, result: RawResult, duration: Duration) -> Value {
    let is_error = result.is_error;
    let duration_ms = duration.as_millis() as u64;
    let status = if is_error { "error" } else { "success" };
    let mut text = combined_text(&result.content);
    let meta_line = result
        .structured
        .as_ref()
        .and_then(|structured| summarize_structured(structured, &text));
    if let Some(meta_line) = meta_line {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str("[meta] ");
        text.push_str(&meta_line);
    }
    let mut content: Vec<Value> = result
        .content
        .into_iter()
        .filter(|block| block.get("type").and_then(Value::as_str) != Some("text"))
        .collect();
    if !text.is_empty() || content.is_empty() {
        content.insert(0, text_content(text));
    }
    let mut fs_meta = Map::new();
    fs_meta.insert(
        "compress".to_string(),
        json!(CompressMode::Lossless.as_str()),
    );
    fs_meta.insert("durationMs".to_string(), json!(duration_ms));
    fs_meta.insert("status".to_string(), json!(status));
    fs_meta.insert("toolName".to_string(), json!(tool_name));
    fs_meta.extend(result.meta);
    let mut out = Map::new();
    out.insert("content".to_string(), Value::Array(content));
    out.insert("_meta".to_string(), json!({ "fsMcpResult": fs_meta }));
    if is_error {
        out.insert("isError".to_string(), Value::Bool(true));
    }
    Value::Object(out)
}
// Compact one-line JSON of the structured fields the text lacks, or None when nothing is left.
fn summarize_structured(structured: &Value, text: &str) -> Option<String> {
    let mut pruned = prune_meta_value(structured, text)?;
    // 배치 상위 건수 (헤더 중복)
    if structured.get("results").is_some_and(Value::is_array)
        && let Some(root) = pruned.as_object_mut()
    {
        root.remove("totalCount");
        if root.is_empty() {
            return None;
        }
    }
    serde_json::to_string(&pruned).ok()
}
fn prune_meta_value(node: &Value, text: &str) -> Option<Value> {
    match node {
        Value::Null => None,
        Value::Object(fields) => {
            let mut kept = Map::new();
            for (key, child) in fields {
                let key_name = key.as_str();
                let is_off = *child == Value::Bool(false) && META_FLAG_KEYS.contains(&key_name);
                if is_off || META_NOISE_KEYS.contains(&key_name) {
                    continue;
                }
                if META_ECHO_KEYS.contains(&key.as_str())
                    && child.as_str().is_some_and(|echo| text.contains(echo))
                {
                    continue;
                }
                if let Some(pruned) = prune_meta_value(child, text) {
                    kept.insert(key.clone(), pruned);
                }
            }
            // 배치 항목 data 래퍼 해제
            if kept.len() == 1
                && let Some(inner) = kept.remove("data")
            {
                return Some(inner);
            }
            if kept.is_empty() {
                None
            } else {
                Some(Value::Object(kept))
            }
        }
        // 항목 위치 보존 (빈 항목 null)
        Value::Array(entries) => {
            let pruned: Vec<Value> = entries
                .iter()
                .map(|entry| prune_meta_value(entry, text).unwrap_or(Value::Null))
                .collect();
            if pruned.iter().all(Value::is_null) {
                None
            } else {
                Some(Value::Array(pruned))
            }
        }
        scalar => Some(scalar.clone()),
    }
}
// 6. Normalize content -----------------------------------------------------------------------
// content 항목을 그대로 통과시켜 본문 전체 복사를 호출마다 1회 제거한다.
fn normalize_content(content: Vec<Value>) -> Vec<Value> {
    if content.is_empty() {
        return vec![text_content(String::new())];
    }
    content
}
// 7. Combined text --------------------------------------------------------------------------
// Accumulate directly into a pre-sized String without an intermediate `Vec<&str>` allocation.
fn combined_text(content: &[Value]) -> String {
    let mut total_len = 0usize;
    let mut first = true;
    for item in content {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            if !first {
                total_len += 1;
            }
            total_len += text.len();
            first = false;
        }
    }
    let mut out = String::with_capacity(total_len);
    let mut first = true;
    for item in content {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            if !first {
                out.push('\n');
            }
            out.push_str(text);
            first = false;
        }
    }
    out
}
// 8. Display text --------------------------------------------------------------------------
fn create_display_text(
    tool_name: &str,
    status: &str,
    standard: &Value,
    duration_ms: u64,
    truncated: bool,
) -> String {
    let items = standard["data"]["structuredContent"]["totalCount"]
        .as_u64()
        .or_else(|| {
            standard["data"]["structuredContent"]["results"]
                .as_array()
                .map(|items| items.len() as u64)
        })
        .unwrap_or(1);
    let duration = duration_ms as f64 / 1000.0;
    let truncated_line = if truncated {
        "• truncated = true\n"
    } else {
        ""
    };

    format!(
        "-----------------------------------\n\
          • tool = {tool_name}\n\
          • items = {items}\n\
          • status = {status}\n\
          {truncated_line}\
          • duration = {duration:.3} sec\n\
          -----------------------------------"
    )
}
// 9. Sent reply probe ---------------------------------------------------------
// truncated 필드 값과 실제 본문 절단 여부
#[cfg(test)]
pub(crate) fn probe_sent_reply(tool_name: &str, reply: RawResult, mode: CompressMode) -> [bool; 2] {
    let (host, limit) = (ClientHost::ClaudeCode, max_output_bytes());
    let budget = whole_reply_budget(host, mode, limit, &[&reply], 0);
    let sent = normalize_within(tool_name, reply, Duration::ZERO, budget, mode);
    let (body, fields) = match mode {
        CompressMode::Off => {
            let data = &sent["structuredContent"]["data"];
            (&data["content"], data["structuredContent"].clone())
        }
        CompressMode::Lossless => {
            let text = sent["content"][0]["text"].as_str().unwrap();
            let (_, meta) = text.rsplit_once("[meta] ").unwrap();
            (&sent["content"], serde_json::from_str(meta).unwrap())
        }
    };
    let text = body[0]["text"].as_str().unwrap();
    [
        fields["truncated"] == true,
        text.contains("\n[truncated: kept "),
    ]
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_sizes_match_serde_serialization() {
        // 전 ASCII 제어 문자와 다바이트 문자
        let mut samples: Vec<String> = (0u8..0x80)
            .map(|byte| format!("a{}z", char::from(byte)))
            .collect();
        samples.push("\"quoted\" \\path\\ 한글 \u{7f} \u{80} \u{1F600}\r\n\t".repeat(50));
        samples.push(String::new());
        for text in &samples {
            let serialized = serialized_len(&Value::String(text.clone())) - 2;
            assert_eq!(escaped_len(text), serialized, "{text:?}");
            let per_byte: usize = text.bytes().map(escaped_byte_width).sum();
            assert_eq!(escaped_len(text), per_byte, "{text:?}");
            let block = json!({
                "type": "text",
                "text": text,
                "extra\n": [1, "two\t"],
                "note": "n\"q"
            });
            assert_eq!(
                content_item_bytes(&block, CompressMode::Off),
                serialized_len(&block) + 1,
                "{text:?}"
            );
        }
        let image = json!({ "type": "image", "data": "x" });
        assert_eq!(content_item_bytes(&image, CompressMode::Off), 64);
    }
    #[test]
    fn output_budget_handles_escaped_utf8_text() {
        let controls: String = (0u8..=127).map(char::from).collect();
        let payload = format!("{controls}한글🙂\r\t").repeat(500);
        let response = normalize_tool_result(
            "read-whole-files",
            RawResult::structured(payload, json!({ "bytes": 1 })),
            Duration::ZERO,
        );
        assert!(
            serde_json::to_vec(&response["structuredContent"])
                .unwrap()
                .len()
                <= max_output_bytes()
        );
        assert_eq!(response["_meta"]["fsMcpResult"]["outputTruncated"], true);
    }
    #[test]
    fn escape_heavy_body_keeps_content_instead_of_zero_bytes() {
        // 이스케이프 과다 본문 0바이트 회귀
        let payload = "let path = \"C:\\\\dir\\\\file\";\n".repeat(8_000);
        let response = normalize_tool_result(
            "read-whole-files",
            RawResult::structured(payload, json!({ "bytes": 1 })),
            Duration::ZERO,
        );
        let standard = serde_json::to_vec(&response["structuredContent"]).unwrap();
        assert!(standard.len() <= max_output_bytes(), "{}", standard.len());
        let text = response["structuredContent"]["data"]["content"][0]["text"]
            .as_str()
            .unwrap();
        assert!(
            text.len() > max_output_bytes() / 2,
            "kept only {} bytes",
            text.len()
        );
        assert!(text.contains("[truncated: kept"));
    }
    #[test]
    fn normalizes_error_result() {
        let result = build_envelope("x", RawResult::error("boom"), Duration::from_millis(1));
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["structuredContent"]["error"]["message"],
            "Error: boom"
        );
        assert_eq!(result["_meta"]["fsMcpResult"]["status"], "error");
        // 오류 사유 노출
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("Error: boom")
        );
    }
    #[test]
    fn item_scope_reports_exact_continuation_cursor() {
        let body = format!("C:/tmp/a.txt:\n{}", "abcdefghi\n".repeat(5_000));
        let mut raw = RawResult::structured(body, json!({ "path": "C:/tmp/a.txt", "offset": 100 }));
        let scope = TruncateScope::Item("read-whole-files");
        enforce_payload_budget(&mut raw, 10_000, 1, CompressMode::Off, scope);
        let text = raw.content[0]["text"].as_str().unwrap();
        let kept_chars = text
            .split_once('\n')
            .unwrap()
            .1
            .split("\n[truncated")
            .next()
            .unwrap()
            .chars()
            .count() as u64;
        assert!(
            text.contains(&format!("next: offset={}", 100 + kept_chars)),
            "{text}"
        );

        let lines: String = (1..=4_000)
            .map(|number| format!("{number}: line body\n"))
            .collect();
        let mut ranged = RawResult::structured(
            format!("C:/tmp/b.txt:\n{lines}"),
            json!({ "returned": 4_000 }),
        );
        enforce_payload_budget(
            &mut ranged,
            10_000,
            1,
            CompressMode::Off,
            TruncateScope::Item("read-file-lines"),
        );
        let text = ranged.content[0]["text"].as_str().unwrap();
        let last = text
            .split("\n[truncated")
            .next()
            .unwrap()
            .trim_end()
            .rsplit('\n')
            .next()
            .unwrap();
        let number: u64 = last.split_once(": ").unwrap().0.parse().unwrap();
        assert!(
            text.contains(&format!("next: start_line={}", number + 1)),
            "{text}"
        );

        // 줄 경계 스냅 범위보다 긴 줄이 잘리면 같은 줄부터 재안내
        let long_line = format!(
            "C:/tmp/c.txt:\n1: short\n2: {}\n3: tail",
            "y".repeat(20_000)
        );
        let mut cut = RawResult::structured(long_line, json!({ "returned": 3 }));
        enforce_payload_budget(
            &mut cut,
            10_000,
            1,
            CompressMode::Off,
            TruncateScope::Item("read-file-lines"),
        );
        let text = cut.content[0]["text"].as_str().unwrap();
        assert!(
            text.contains("next: start_line=2 (line 2 was cut"),
            "{}",
            &text[text.len().saturating_sub(300)..]
        );
    }
    #[test]
    fn a_cut_read_names_the_next_line() {
        let next = |structured: Value| {
            let body = format!("C:/a.txt:\n{}", "abcdefghi\n".repeat(5_000));
            let mut read = RawResult::structured(body, structured);
            let scope = TruncateScope::Item("read-whole-files");
            enforce_payload_budget(&mut read, 10_000, 1, CompressMode::Lossless, scope);
            let text = read.content[0]["text"].as_str().unwrap();
            let (kept, notice) = text.split_once("\n[truncated: ").unwrap();
            let lines = kept.matches('\n').count() - 1;
            (lines, notice.split_once("next: ").unwrap().1.to_string())
        };
        let (lines, cursor) = next(json!({ "bytes": 50_000, "lineCount": 5_000 }));
        let expected = format!("offset={} or start_line={}]", lines * 10, lines + 1);
        assert_eq!(cursor, expected);
        let (lines, cursor) =
            next(json!({ "bytes": 90_000, "lineCount": 9_000, "offset": 70, "startLine": 8 }));
        let expected = format!("offset={} or start_line={}]", 70 + lines * 10, lines + 8);
        assert_eq!(cursor, expected);
        // 줄 번호를 모르는 본문 (PDF, 시작 줄 없는 구간)
        for unknown in [
            json!({ "pdf": true, "chars": 50_000 }),
            json!({ "lineCount": 9_000, "offset": 70 }),
        ] {
            assert!(!next(unknown).1.contains("start_line"));
        }
    }
    #[test]
    fn a_multibyte_near_miss_is_whole_for_claude_code_only() {
        let budget_of = |host: ClientHost, mode: CompressMode, text: String| {
            let read = RawResult::structured(text, json!({ "path": "C:/a.txt" }));
            whole_reply_budget(host, mode, 10_000, &[&read], 0)
        };
        let (claude, lossless) = (ClientHost::ClaudeCode, CompressMode::Lossless);
        let near = format!("{}{}", "가".repeat(2_000), "a".repeat(5_500));
        assert_eq!(budget_of(claude, lossless, near.clone()), 12_500);
        for (host, mode, text) in [
            (ClientHost::Codex, lossless, near.clone()),
            (ClientHost::CopilotCli, lossless, near.clone()),
            (claude, CompressMode::Off, near),
            // 글자 수 초과, 바이트 비율 초과
            (claude, lossless, "a".repeat(10_100)),
            (claude, lossless, "가".repeat(4_300)),
        ] {
            assert_eq!(budget_of(host, mode, text), 10_000, "{host:?} {mode:?}");
        }
    }
    #[test]
    fn output_budget_follows_env_overrides() {
        assert_eq!(
            resolve_output_budget(None, None, None, None),
            MAX_STANDARD_BYTES
        );
        assert_eq!(
            resolve_output_budget(None, None, Some("50000"), None),
            60_000
        );
        assert_eq!(
            resolve_output_budget(None, Some("12345"), Some("50000"), None),
            12_345
        );
        assert_eq!(
            resolve_output_budget(None, Some("10"), None, None),
            MIN_OUTPUT_BYTES
        );
        assert_eq!(
            resolve_output_budget(None, Some("junk"), None, None),
            MAX_STANDARD_BYTES
        );
        // config.toml max_bytes 최우선
        assert_eq!(
            resolve_output_budget(Some(40_000), None, Some("50000"), None),
            40_000
        );
        assert_eq!(
            resolve_output_budget(Some(40_000), Some("12345"), None, None),
            40_000
        );
        assert_eq!(
            resolve_output_budget(Some(1), None, None, None),
            MIN_OUTPUT_BYTES
        );
        // 호스트 기본값은 명시값 다음
        assert_eq!(resolve_output_budget(None, None, None, Some(9_000)), 9_000);
        assert_eq!(
            resolve_output_budget(None, None, Some("50000"), Some(9_000)),
            60_000
        );
        assert_eq!(
            resolve_output_budget(Some(40_000), None, None, Some(9_000)),
            40_000
        );
    }
    #[test]
    fn lossless_envelope_sends_plain_text_without_structured_content() {
        let body = "read-whole-files: 1/1 succeeded\n\n- [1] OK\nC:\\tmp\\a.txt:\nline \"one\"\r\n";
        let structured = json!({
          "failedCount": 0,
          "results": [{ "data": { "backend": "native-rust", "bytes": 12, "path": "C:\\tmp\\a.txt" }, "index": 1, "ok": true }],
          "succeededCount": 1,
          "toolName": "read-whole-files",
          "totalCount": 1
        });
        let result = build_text_envelope(
            "read-whole-files",
            RawResult::structured(body, structured),
            Duration::from_millis(3),
        );
        assert!(result.get("structuredContent").is_none());
        assert!(result.get("isError").is_none());
        let text = result["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text,
            format!("{body}\n[meta] {{\"results\":[{{\"bytes\":12}}]}}")
        );
        assert_eq!(result["_meta"]["fsMcpResult"]["durationMs"], 3);
        assert_eq!(result["_meta"]["fsMcpResult"]["compress"], "lossless");
    }
    #[test]
    fn lossless_envelope_omits_meta_line_when_text_covers_it() {
        let structured = json!({ "results": [{ "data": { "backend": "native-grep", "path": "C:/x" }, "index": 1, "ok": true }], "totalCount": 1 });
        let result = build_text_envelope(
            "show-folder-tree",
            RawResult::structured("C:/x:\na.txt", structured),
            Duration::ZERO,
        );
        assert_eq!(result["content"][0]["text"], "C:/x:\na.txt");
    }
    #[test]
    fn lossless_envelope_keeps_item_positions_and_errors() {
        let structured = json!({ "results": [{ "data": { "path": "C:/a" }, "index": 1, "ok": true }, { "data": { "returned": 3 }, "index": 2, "ok": true }] });
        let result = build_text_envelope(
            "read-whole-files",
            RawResult::structured("C:/a:\nx", structured),
            Duration::ZERO,
        );
        assert!(
            result["content"][0]["text"]
                .as_str()
                .unwrap()
                .ends_with("[meta] {\"results\":[null,{\"returned\":3}]}")
        );

        let failed = build_text_envelope("x", RawResult::error("boom"), Duration::ZERO);
        assert_eq!(failed["isError"], true);
        assert_eq!(failed["content"][0]["text"], "Error: boom");
        assert_eq!(failed["_meta"]["fsMcpResult"]["status"], "error");
    }
    #[test]
    fn a_cut_line_window_still_says_how_many_lines_it_read() {
        let cut = |budget: usize| {
            let body = format!("C:/a:\n{}", "7: some text\n".repeat(400));
            let read = json!({ "path": "C:/a", "returned": 400 });
            let mut window = RawResult::structured(body, read);
            let scope = TruncateScope::Item("read-file-lines");
            drop_text_fields("read-file-lines", &mut window, CompressMode::Lossless);
            enforce_payload_budget(&mut window, budget, 1, CompressMode::Lossless, scope);
            let sent = content_bytes(&window, 1, CompressMode::Lossless, budget)
                + structured_bytes(&window, budget, CompressMode::Lossless);
            assert!(sent <= budget, "{sent}");
            window.structured.unwrap().get("returned").cloned()
        };
        assert_eq!(cut(2_000), Some(json!(400)));
        assert_eq!(cut(20_000), None);
    }
    #[test]
    fn lossless_meta_leaves_out_fields_the_tool_text_states() {
        let line = |tool: &str, structured: Value| {
            let mut result = RawResult::structured("C:/a", structured);
            drop_text_fields(tool, &mut result, CompressMode::Lossless);
            summarize_structured(&result.structured.unwrap(), "C:/a")
        };
        let stat = json!({ "path": "C:/a", "isFile": true, "len": 5, "readonly": false, "created": 7, "sha256": "ab" });
        assert_eq!(line("get-path-info", stat).unwrap(), "{\"created\":7}");
        let rows = json!({ "count": 300, "truncated": true, "processes": [{ "pid": 4 }] });
        assert_eq!(
            line("list-processes", rows).unwrap(),
            "{\"count\":300,\"truncated\":true}"
        );
        // 실제 편집의 횟수는 배치 본문에 없어 유지
        let edit = json!({ "file_path": "C:/a", "replacements": 2, "bytes": 9 });
        assert_eq!(
            line("replace-text-block", edit.clone()).unwrap(),
            "{\"bytes\":9,\"replacements\":2}"
        );
        assert_eq!(
            line("replace-pattern-in-files", edit).unwrap(),
            "{\"bytes\":9}"
        );
        // 다른 도구의 같은 이름 필드와 데이터의 false 는 유지
        let other = json!({ "returned": 3, "len": 5, "enabled": false, "timedOut": false });
        assert_eq!(
            line("search-file-contents", other).unwrap(),
            "{\"enabled\":false,\"len\":5,\"returned\":3}"
        );
    }
    #[test]
    fn lossless_envelope_keeps_image_blocks() {
        let raw = RawResult {
            content: vec![json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" })],
            structured: Some(json!({ "bytes": 3 })),
            is_error: false,
            meta: Map::new(),
        };
        let result = build_text_envelope("read-whole-files", raw, Duration::ZERO);
        assert_eq!(result["content"][0]["text"], "[meta] {\"bytes\":3}");
        assert_eq!(result["content"][1]["type"], "image");
    }
    #[test]
    fn display_text_has_no_ansi_escape_codes() {
        let standard = json!({ "data": { "structuredContent": { "totalCount": 5 } } });
        let display = create_display_text("read-whole-files", "success", &standard, 1, true);
        assert_eq!(
            display,
            "-----------------------------------\n• tool = read-whole-files\n• items = 5\n• status = success\n• truncated = true\n• duration = 0.001 sec\n-----------------------------------"
        );
        assert!(!display.contains('\u{1b}'));
    }
    #[test]
    fn compact_success_envelope_drops_static_fields() {
        let raw = RawResult::structured("body", json!({ "totalCount": 1 }));
        let result = build_envelope("x", raw, Duration::from_millis(1));
        let standard = &result["structuredContent"];
        assert!(standard.get("error").is_none());
        assert!(standard.get("schemaVersion").is_none());
        assert!(standard.get("status").is_none());
        assert!(standard.get("toolName").is_none());
        assert!(standard["durationMs"].is_u64());
        assert_eq!(standard["data"]["content"][0]["text"], "body");
    }
    #[test]
    fn output_budget_truncates_oversized_text() {
        let mut raw = RawResult::structured("x".repeat(50_000), json!({ "totalCount": 1 }));
        enforce_output_budget("read-whole-files", &mut raw, 10_000, CompressMode::Off);
        let text = raw.content[0]["text"].as_str().unwrap();
        assert!(text.len() < 10_000, "{}", text.len());
        assert!(text.contains("[truncated: kept"));
        assert_eq!(raw.meta["outputTruncated"], Value::Bool(true));
    }
    #[test]
    fn a_cut_body_turns_the_truncated_field_on_within_the_budget() {
        let listing = |fields: Value, budget: usize, mode: CompressMode| {
            let mut reply = RawResult::structured("C:/a/b.txt\n".repeat(300), fields);
            let scope = TruncateScope::Item("show-folder-tree");
            enforce_payload_budget(&mut reply, budget, 1, mode, scope);
            let sent = content_bytes(&reply, 1, mode, budget) + structured_bytes(&reply, 0, mode);
            assert!(sent <= budget, "{sent} > {budget} {mode:?}");
            reply.structured.unwrap()
        };
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            let whole = json!({ "entryCount": 300, "truncated": false });
            for budget in 1_000..1_100 {
                assert_eq!(listing(whole.clone(), budget, mode)["truncated"], true);
            }
            assert_eq!(listing(whole.clone(), 10_000, mode), whole);
            // 필드 없는 도구는 안내문만
            let unmarked = json!({ "bytes": 3_300 });
            assert_eq!(listing(unmarked.clone(), 1_000, mode), unmarked);
        }
    }
    #[test]
    fn sqlite_row_cut_inside_itself_is_marked_as_truncated() {
        let (lossless, off) = (CompressMode::Lossless, CompressMode::Off);
        for (cell, mode, is_cut) in [
            ("x".repeat(60_000), lossless, true),
            ("x".repeat(60_000), off, true),
            ("x".repeat(29_000), lossless, false),
            ("x".repeat(29_000), off, false),
            // 바이트만 한도를 넘는 한글
            ("가".repeat(11_000), lossless, false),
        ] {
            let args = json!({ "path": ":memory:", "sql": "SELECT ? AS a", "params": [cell] });
            let reply = crate::tools::sqlite::handle_run_sqlite_sql(&args);
            let sent = probe_sent_reply("run-sqlite-sql", reply, mode);
            assert_eq!(sent, [is_cut; 2], "{} {mode:?}", cell.len());
        }
    }
    #[test]
    fn output_budget_keeps_small_results_byte_identical() {
        let mut raw = RawResult::structured("small body", json!({ "totalCount": 1 }));
        enforce_output_budget(
            "read-whole-files",
            &mut raw,
            MAX_STANDARD_BYTES,
            CompressMode::Off,
        );
        assert_eq!(raw.content[0]["text"], "small body");
        assert!(!raw.meta.contains_key("outputTruncated"));
    }
    #[test]
    fn output_budget_counts_error_text_copies() {
        let mut raw = RawResult::error("e".repeat(30_000));
        enforce_output_budget("read-whole-files", &mut raw, 10_000, CompressMode::Off);
        let text = raw.content[0]["text"].as_str().unwrap().to_string();
        assert!(text.contains("[truncated: kept"));
        let envelope = build_envelope("x", raw, Duration::from_millis(1));
        let standard = serde_json::to_string(&envelope["structuredContent"]).unwrap();
        assert!(standard.len() <= 10_000, "{}", standard.len());
    }
    #[test]
    fn lossless_error_keeps_single_text_copy() {
        let mut lossless = RawResult::error("e".repeat(8_000));
        enforce_output_budget(
            "commit-git-staged",
            &mut lossless,
            9_000,
            CompressMode::Lossless,
        );
        assert!(!lossless.meta.contains_key("outputTruncated"));
        let mut off = RawResult::error("e".repeat(8_000));
        enforce_output_budget("commit-git-staged", &mut off, 9_000, CompressMode::Off);
        assert_eq!(off.meta["outputTruncated"], Value::Bool(true));
    }
    #[test]
    fn output_budget_drops_structured_tail_when_text_is_small() {
        let results: Vec<Value> = (0..500)
      .map(|index| json!({ "index": index, "ok": true, "data": { "path": format!("C:/tmp/file-{index}.txt") } }))
      .collect();
        let mut raw =
            RawResult::structured("list", json!({ "results": results, "totalCount": 500 }));
        enforce_output_budget("read-whole-files", &mut raw, 8_000, CompressMode::Off);
        let structured = raw.structured.as_ref().unwrap();
        let kept = structured["results"].as_array().unwrap().len() as u64;
        let dropped = structured["resultsDropped"].as_u64().unwrap();
        assert!(kept < 500);
        assert_eq!(kept + dropped, 500);
    }
    #[test]
    fn oversized_metadata_gives_way_before_the_body() {
        for mode in [CompressMode::Lossless, CompressMode::Off] {
            let body = "body line\n".repeat(500);
            let mut raw =
                RawResult::structured(body.clone(), json!({ "note": "n".repeat(50_000) }));
            enforce_output_budget("show-git-status", &mut raw, 10_000, mode);
            assert_eq!(raw.content[0]["text"], body);
            assert_eq!(raw.structured.unwrap()["structuredTruncated"], true);
            assert_eq!(raw.meta["outputTruncated"], true);
        }
    }
    #[test]
    fn output_budget_exempts_image_blocks() {
        let mut raw = RawResult {
            content: vec![
                json!({ "type": "image", "data": "A".repeat(200_000), "mimeType": "image/png" }),
            ],
            structured: Some(json!({ "bytes": 200_000 })),
            is_error: false,
            meta: Map::new(),
        };
        enforce_output_budget("read-whole-files", &mut raw, 10_000, CompressMode::Off);
        assert_eq!(raw.content[0]["data"].as_str().unwrap().len(), 200_000);
        assert!(!raw.meta.contains_key("outputTruncated"));
    }
    #[test]
    fn normalize_tool_result_truncates_oversized_bodies_under_budget() {
        let raw = RawResult::structured("y".repeat(400_000), json!({ "totalCount": 1 }));
        let result = normalize_tool_result("read-whole-files", raw, Duration::from_millis(1));
        let standard = serde_json::to_string(&result["structuredContent"]).unwrap();
        assert!(standard.len() <= max_output_bytes(), "{}", standard.len());
        assert!(standard.contains("[truncated: kept"));
        assert_eq!(
            result["_meta"]["fsMcpResult"]["outputTruncated"],
            Value::Bool(true)
        );
    }
    #[test]
    fn normalize_content_passes_items_through_without_rewrapping() {
        // sanitizer가 identity인 동안 text 항목은 재래핑 없이 그대로 전달됨(본문 복사 제거).
        // 버킷 보이는 비텍스트 바이너리 바이트도 손실 없이 보존되어야 함.
        let image = json!({ "type": "image", "data": "AAAA", "mimeType": "image/png" });
        let normalized = normalize_content(vec![text_content("body".to_string()), image.clone()]);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0]["type"], "text");
        assert_eq!(normalized[0]["text"], "body");
        assert_eq!(normalized[1], image);
    }
    #[test]
    fn batch_image_block_reaches_top_level_content_in_off_mode() {
        let dir =
            std::env::temp_dir().join(format!("rust-fs-mcp-batch-image-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let text_path = dir.join("a.txt");
        std::fs::write(&text_path, "hello\n").unwrap();
        // 4x4 RGBA PNG 시그니처·IHDR·IEND 바이트 (read-whole-files는 확장자로 이미지 판정)
        let png: Vec<u8> = vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x04, 0x08, 0x06, 0x00, 0x00,
            0x00, 0xA9, 0xF1, 0x9E, 0x7E, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
            0x42, 0x60, 0x82,
        ];
        let image_path = dir.join("b.png");
        std::fs::write(&image_path, &png).unwrap();
        let batch = crate::tools::fs::handle_read_whole_files(&json!({
            "paths": [text_path.display().to_string(), image_path.display().to_string()]
        }));
        let envelope = build_envelope("read-whole-files", batch, Duration::ZERO);
        let content = envelope["content"].as_array().unwrap();
        assert_eq!(content.len(), 2, "{envelope}");
        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["mimeType"], "image/png");
        let encoded = content[1]["data"].as_str().unwrap();
        let standard = serde_json::to_string(&envelope["structuredContent"]).unwrap();
        assert!(!standard.contains(encoded), "{standard}");
        let body = envelope["structuredContent"]["data"]["content"][0]["text"]
            .as_str()
            .unwrap();
        let note = format!(
            "- [2] OK {} (image/png, {} bytes)",
            image_path.display(),
            png.len()
        );
        assert!(body.contains(&note), "{body}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn normalize_content_fills_empty_with_one_text_block() {
        let normalized = normalize_content(Vec::new());
        assert_eq!(normalized.len(), 1);
        assert_eq!(normalized[0]["type"], "text");
        assert_eq!(normalized[0]["text"], "");
    }
}

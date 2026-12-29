//! extract.rs
//! tools::web::extract
//!
//! convert-html-to-text handler: offline HTML -> text / markdown / links / readability conversion.
//! Files are decoded by BOM, declared charset, or detection; binary and empty input is an error.
//!

use super::opt_str;
use crate::core::batch::{create_batch_response, parallel_plan, run_batch, run_batch_parallel};
use crate::core::config::existing_path;
use crate::core::response::RawResult;
use crate::core::web::{binary_body, decode_body, empty_render_reason, parse_dump, render_html};
use crate::tools::args::common::readable_path;
use serde_json::{Value, json};
use std::fs;

// 인라인 HTML 합산이 이 미만이면 convert-html-to-text는 순차 실행이 더 싸다(go extractParallelBytes).
const EXTRACT_PARALLEL_BYTES: usize = 128 * 1024;

// 1. convert-html-to-text (offline HTML conversion) ---------------------------
pub fn handle_convert_html_to_text(args: &Value) -> RawResult {
    let Some(items) = args.get("items").and_then(Value::as_array) else {
        return RawResult::error(
            "items must be an array; wrap a single operation as items:[{...}]",
        );
    };
    // 경로 기반 아이템이 없고 인라인 HTML 합산이 작으면 병렬 디스패치 비용만 더해진다.
    let inline_only = items
        .iter()
        .all(|item| item.get("path").and_then(Value::as_str).is_none());
    let inline_bytes: usize = items
        .iter()
        .map(|item| {
            item.get("html")
                .and_then(Value::as_str)
                .map(str::len)
                .unwrap_or(0)
        })
        .sum();
    let results = if inline_only && inline_bytes < EXTRACT_PARALLEL_BYTES {
        run_batch(items, extract_one)
    } else {
        run_batch_parallel(items, parallel_plan(), extract_one)
    };
    create_batch_response("convert-html-to-text", results, true)
}

fn extract_one(item: &Value) -> RawResult {
    let dump_str = opt_str(item, "dump").unwrap_or("markdown");
    let mode = match parse_dump(dump_str) {
        Ok(mode) => mode,
        Err(error) => return RawResult::error(error),
    };
    let base = opt_str(item, "baseUrl");

    let (label, html) = if let Some(html) = opt_str(item, "html") {
        ("inline".to_string(), html.to_string())
    } else if let Some(path) = opt_str(item, "path") {
        let resolved = match readable_path(path).and_then(existing_path) {
            Ok(resolved) => resolved,
            Err(error) => return RawResult::error(error),
        };
        let shown = resolved.display().to_string();
        let bytes = match fs::read(&resolved) {
            Ok(bytes) => bytes,
            Err(error) => return RawResult::error(format!("Failed to read {shown}: {error}")),
        };
        if let Some(kind) = binary_body("", &bytes) {
            return RawResult::error(format!(
                "{shown} is {kind}, not HTML; open it with read-whole-files"
            ));
        }
        (shown, decode_body("text/html", &bytes))
    } else {
        return RawResult::error("html or path is required");
    };

    let rendered = match render_html(mode, &html, base) {
        Ok(rendered) => rendered,
        Err(error) => return RawResult::error(error),
    };
    if let Some(reason) = empty_render_reason(mode, &html, &rendered, base) {
        return RawResult::error(format!("Nothing to extract from {label}: {reason}"));
    }
    // chars는 rune 수(go utf8.RuneCountInString 대응). ASCII면 len으로 스캔을 생략.
    let chars = if rendered.is_ascii() {
        rendered.len()
    } else {
        rendered.chars().count()
    };
    RawResult::structured(
        format!("{label}:\n{rendered}"),
        json!({ "dump": dump_str, "chars": chars }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_extract_inline_markdown() {
        let result = handle_convert_html_to_text(&json!({
            "items": [{ "html": "<h1>Hi</h1><p>Body</p>", "dump": "markdown" }]
        }));
        assert!(!result.is_error);
        let text = result.content[0]["text"].as_str().unwrap_or_default();
        assert!(text.contains("# Hi"), "got: {text}");
    }
    #[test]
    fn web_extract_markdown_links_use_the_base() {
        let html = "<a href=\"b\">b</a> <img src=\"/i.png\" alt=\"i\">";
        for (base, expected) in [
            (
                json!("https://ex.com/a/c"),
                "[b](https://ex.com/a/b) ![i](https://ex.com/i.png)",
            ),
            (json!(null), "[b](b) ![i](/i.png)"),
        ] {
            let result = handle_convert_html_to_text(
                &json!({ "items": [{ "html": html, "baseUrl": base }] }),
            );
            let text = result.content[0]["text"].as_str().unwrap_or_default();
            assert!(text.contains(expected), "{base}: {text}");
        }
    }

    #[test]
    fn web_extract_requires_html_or_path() {
        let result = handle_convert_html_to_text(&json!({ "items": [{ "dump": "text" }] }));
        // Batch of one failing item marks the whole response as error.
        assert!(result.is_error);
    }
}

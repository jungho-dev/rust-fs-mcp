//! pdf.rs
//! tools::web::pdf
//!
//! Text of a fetched PDF: the body goes to a temporary file that pdftotext reads (tools::fs).
//! A file that a killed server left behind is removed by a later PDF read.
//!

use super::download::sweep_orphans;
use super::fetch::run_watched;
use crate::core::web::{FetchOptions, timeout_error};
use crate::tools::fs::pdf_text;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

// pdf_text가 글 없는 PDF에 주는 안내의 앞부분
const NO_TEXT: &str = "(no extractable text";
// 임시 파일 이름의 앞부분과 확장자
const TEMP_NAME: (&str, &str) = ("rust-fs-mcp-pdf-", ".pdf");
static FILE_SERIAL: AtomicU64 = AtomicU64::new(0);

// 1. Temporary file -----------------------------------------------------------
struct PdfFile {
    path: PathBuf,
}
impl PdfFile {
    fn write(dir: &Path, body: &[u8]) -> Result<Self, String> {
        sweep_orphans(dir, TEMP_NAME, Instant::now());
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        let (prefix, suffix) = TEMP_NAME;
        let path = dir.join(format!(
            "{prefix}{}-{stamp}-{}{suffix}",
            std::process::id(),
            FILE_SERIAL.fetch_add(1, Ordering::Relaxed)
        ));
        let describe = |error| format!("temporary PDF file could not be written: {error}");
        let mut target = File::create_new(&path).map_err(describe)?;
        let file = Self { path };
        target.write_all(body).map_err(describe)?;
        Ok(file)
    }
}
impl Drop for PdfFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

// 2. Text ---------------------------------------------------------------------
pub(crate) fn is_pdf(body: &[u8]) -> bool {
    body.starts_with(b"%PDF-")
}
// 쪽별 텍스트, 글이 없거나 읽지 못하면 한 줄 사유
pub(super) fn read_pdf(body: &[u8], opts: &FetchOptions) -> Result<String, String> {
    read_pdf_pages(body, None, opts)
}
pub(crate) fn read_pdf_pages(
    body: &[u8],
    pages: Option<(u32, u32)>,
    opts: &FetchOptions,
) -> Result<String, String> {
    let file = PdfFile::write(&std::env::temp_dir(), body)?;
    let time_left = opts.timeout_ms;
    let text = run_watched(opts, move || pdf_text(&file.path, pages))
        .map_err(|reason| {
            if reason != timeout_error(time_left) {
                return reason;
            }
            format!("the text extraction ran out of time: pdftotext had {time_left} ms left of the call's time limit")
        })
        .flatten()
        .map_err(|reason| reason.lines().next().unwrap_or_default().to_string())?;
    if !text.starts_with(NO_TEXT) {
        return Ok(text);
    }
    Err(pages.map_or(text, |(first, last)| {
        format!("no text on pages {first}-{last}: blank, scanned, or past the last page")
    }))
}

// 3. Test fixtures ------------------------------------------------------------
// 쪽마다 한 줄인 PDF 1.4
#[cfg(test)]
pub(crate) fn two_page_pdf(first: &str, second: &str) -> String {
    let stream = |line: &str| {
        let content = format!("BT /F1 24 Tf 72 700 Td ({line}) Tj ET");
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
    };
    let page = |content: usize| {
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents {content} 0 R /Resources << /Font << /F1 7 0 R >> >> >>"
        )
    };
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        page(5),
        page(6),
        stream(first),
        stream(second),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut pdf = "%PDF-1.4\n".to_string();
    let mut table = "0000000000 65535 f \n".to_string();
    for (index, body) in objects.iter().enumerate() {
        table.push_str(&format!("{:010} 00000 n \n", pdf.len()));
        pdf.push_str(&format!("{} 0 obj\n{body}\nendobj\n", index + 1));
    }
    let table_start = pdf.len();
    let size = objects.len() + 1;
    pdf.push_str(&format!(
        "xref\n0 {size}\n{table}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{table_start}\n%%EOF\n"
    ));
    pdf
}

#[cfg(test)]
mod tests {
    use super::super::download::ORPHAN_AGE;
    use super::*;

    #[test]
    fn late_extraction_is_not_called_a_connection_failure() {
        let opts = FetchOptions {
            timeout_ms: 0,
            ..FetchOptions::default()
        };
        let reason = read_pdf(two_page_pdf("one", "two").as_bytes(), &opts).unwrap_err();
        assert!(
            reason.starts_with("the text extraction ran out of time"),
            "{reason}"
        );
        assert!(!reason.contains("connection"), "{reason}");
    }
    #[test]
    fn pdf_left_by_a_killed_server_is_removed() {
        let dir = std::env::current_dir().unwrap().join(format!(
            "target/rust-fs-mcp-pdf-orphans-{}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let leave_file = |name: &str| {
            let path = dir.join(name);
            let file = File::create(&path).unwrap();
            file.set_modified(SystemTime::now() - ORPHAN_AGE * 2)
                .unwrap();
            path
        };
        let orphan = leave_file("rust-fs-mcp-pdf-41-17-0.pdf");
        let foreign = leave_file("rust-fs-mcp-pdf-report.pdf");
        let current = PdfFile::write(&dir, b"%PDF-1.4").unwrap();
        assert!(!orphan.exists());
        assert!(foreign.exists() && current.path.exists());
        drop(current);
        fs::remove_dir_all(&dir).unwrap();
    }
}

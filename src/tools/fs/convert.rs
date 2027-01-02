//! convert.rs
//! tools::fs::convert
//!
//! Converts files a read cannot return as-is: PDF text through pdftotext, non-web images to WebP through magick,
//! and heavy PNG or lossless WebP pictures to a light copy (quality 90 when photographic, lossless otherwise).
//! Each path is one argv item with no shell; the magick coder prefix comes from a fixed list.
//! A picture that is already lossy is never re-encoded here.
//!

use crate::core::process::external::{ExternalTool, run_external_bytes};
use std::path::Path;
use std::time::Duration;

const CONVERT_TIMEOUT: Duration = Duration::from_secs(60);
const PAGES_FORMAT_ERROR: &str = "pages must be \"N\" or \"N-M\" (1-based), e.g. \"1-5\"";
// API 의 긴 변 권장 상한
const FIT_SIZE: &str = "2000x2000>";
// 무손실 변환이 이 크기를 넘으면 quality 90 으로 재변환
const CONVERTED_MAX_BYTES: usize = 3_500_000;
// 이 크기를 넘는 PNG·무손실 WebP 만 가벼운 사본 후보
const LIGHT_MIN_BYTES: usize = 300_000;
// 사진으로 보는 밀도 (1000 픽셀당 바이트): 무손실 WebP, PNG 의 빠른 무손실 사본
const PHOTO_WEBP_BYTES_PER_KILOPIXEL: u64 = 400;
const PHOTO_FAST_BYTES_PER_KILOPIXEL: u64 = 600;
const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1A\n";

// 가벼운 사본 후보의 헤더 값
struct LosslessPicture {
    is_png: bool,
    pixels: u64,
}

// 원본 대신 보내는 WebP
pub(crate) struct LightImage {
    pub(crate) webp: Vec<u8>,
    pub(crate) is_lossy: bool,
}

// PDF 쪽별 텍스트
pub(crate) fn pdf_text(path: &Path, pages: Option<(u32, u32)>) -> Result<String, String> {
    // 1. pdftotext 실행
    let mut args = vec![
        "-enc".to_string(),
        "UTF-8".to_string(),
        "-layout".to_string(),
    ];
    if let Some((first, last)) = pages {
        args.extend([
            "-f".to_string(),
            first.to_string(),
            "-l".to_string(),
            last.to_string(),
        ]);
    }
    args.push(path.to_string_lossy().into_owned());
    args.push("-".to_string());
    let output = run_external_bytes(ExternalTool::PdfToText, &args, None, CONVERT_TIMEOUT)?;
    if output.stdout_capped || output.status_code != Some(0) {
        return Err(format!(
            "pdftotext failed for {} (exit {:?}, output capped {}): {}",
            path.display(),
            output.status_code,
            output.stdout_capped,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    // 2. 텍스트 없는 PDF
    let text = String::from_utf8(output.stdout)
        .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
    if text.trim().is_empty() {
        return Ok("(no extractable text: scanned or image-only pages)".to_string());
    }

    // 3. 폼피드 쪽 구분, 쪽 번호 머리줄
    let mut page_texts: Vec<&str> = text.split('\x0C').collect();
    if page_texts.last().is_some_and(|last| last.is_empty()) {
        page_texts.pop();
    }
    let first_page = pages.map_or(1, |(first, _)| first);
    let page_blocks: Vec<String> = (first_page..)
        .zip(page_texts)
        .map(|(page_number, page_text)| {
            format!(
                "--- page {page_number} ---\n{}",
                page_text.trim_end_matches(['\r', '\n'])
            )
        })
        .collect();
    Ok(page_blocks.join("\n"))
}
// pages 인자 해석
pub(crate) fn parse_pages(text: &str) -> Result<(u32, u32), String> {
    let (first_text, last_text) = text.split_once('-').unwrap_or((text, text));
    let digits_only = !first_text.is_empty()
        && !last_text.is_empty()
        && first_text
            .bytes()
            .chain(last_text.bytes())
            .all(|byte| byte.is_ascii_digit());
    let (true, Ok(first), Ok(last)) = (
        digits_only,
        first_text.parse::<u32>(),
        last_text.parse::<u32>(),
    ) else {
        return Err(PAGES_FORMAT_ERROR.to_string());
    };
    if first == 0 || last < first {
        return Err(PAGES_FORMAT_ERROR.to_string());
    }
    Ok((first, last))
}
// 비웹 이미지의 WebP 변환
pub(crate) fn image_to_webp(path: &Path, coder: &str) -> Result<Vec<u8>, String> {
    // 1. 고정 디코더 목록
    if !matches!(
        coder,
        "avif" | "heic" | "heif" | "bmp" | "tiff" | "ico" | "jxl" | "png" | "jpeg" | "gif" | "webp"
    ) {
        return Err(format!("unsupported image type: {coder}"));
    }

    // 2. 무손실 변환
    let lossless = ["-resize", FIT_SIZE, "-define", "webp:lossless=true"];
    let webp = encode_webp(path, coder, &lossless)?;
    if webp.len() <= CONVERTED_MAX_BYTES {
        return Ok(webp);
    }

    // 3. 상한 초과 (손실 재변환)
    encode_webp(path, coder, &["-resize", FIT_SIZE, "-quality", "90"])
}
// 300 KB 넘는 정지 PNG·무손실 WebP 의 가벼운 사본 (원본이 나으면 None)
pub(crate) fn light_image(path: &Path, bytes: &[u8]) -> Option<LightImage> {
    // 1. 후보 판정
    if bytes.len() <= LIGHT_MIN_BYTES {
        return None;
    }
    let picture = read_lossless_picture(bytes)?;
    let coder = if picture.is_png { "png" } else { "webp" };
    let is_dense = bytes.len() as u64 * 1_000 > picture.pixels * PHOTO_WEBP_BYTES_PER_KILOPIXEL;
    if !picture.is_png && !is_dense {
        return None;
    }

    // 2. PNG 의 빠른 무손실 재인코딩 (압축이 약한 PNG 도 있어 파일 크기로 정하지 않음)
    let lossless = [
        "-quality",
        "0",
        "-define",
        "webp:method=0",
        "-define",
        "webp:lossless=true",
        "-define",
        "webp:exact=true",
    ];
    let exact = if picture.is_png {
        Some(encode_light(path, coder, &lossless)?)
    } else {
        None
    };
    if let Some(webp) = exact
        && webp.len() as u64 * 1_000 <= picture.pixels * PHOTO_FAST_BYTES_PER_KILOPIXEL
    {
        let is_smaller = webp.len() < bytes.len();
        return is_smaller.then_some(LightImage {
            webp,
            is_lossy: false,
        });
    }

    // 3. 사진의 quality 90 사본 (좌표가 어긋나지 않게 원래 픽셀 크기,
    // 색 경계 보정 sharp-yuv, 그 시간은 method 2 로 상쇄)
    let lossy = [
        "-quality",
        "90",
        "-define",
        "webp:lossless=false",
        "-define",
        "webp:use-sharp-yuv=1",
        "-define",
        "webp:method=2",
    ];
    let webp = encode_light(path, coder, &lossy)?;
    let is_light = webp.len() < bytes.len() && webp.len() <= CONVERTED_MAX_BYTES;
    is_light.then_some(LightImage {
        webp,
        is_lossy: true,
    })
}
// 가벼운 사본의 인코딩 (실패는 로그 한 줄, 원본 전송)
fn encode_light(path: &Path, coder: &str, options: &[&str]) -> Option<Vec<u8>> {
    match encode_webp(path, coder, options) {
        Ok(webp) => Some(webp),
        Err(error) => {
            eprintln!("rust-fs-mcp: light copy failed: {error}");
            None
        }
    }
}
// magick 으로 첫 장을 WebP 로 인코딩
fn encode_webp(path: &Path, coder: &str, options: &[&str]) -> Result<Vec<u8>, String> {
    // 1. magick 실행
    let source = format!("{coder}:{}[0]", path.display());
    let args: Vec<String> = [source.as_str(), "-auto-orient"]
        .into_iter()
        .chain(options.iter().copied())
        .chain(["webp:-"])
        .map(str::to_string)
        .collect();
    let output = run_external_bytes(ExternalTool::Magick, &args, None, CONVERT_TIMEOUT)?;
    if output.stdout_capped || output.status_code != Some(0) {
        return Err(format!(
            "magick failed for {} (exit {:?}, output capped {}): {}",
            path.display(),
            output.status_code,
            output.stdout_capped,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    // 2. WebP 서명 확인
    if !output.stdout.starts_with(b"RIFF") {
        return Err(format!(
            "magick did not produce WebP for {}",
            path.display()
        ));
    }
    Ok(output.stdout)
}
// 정지 PNG·무손실 WebP 의 픽셀 수 (애니메이션, 손실 WebP, 그 밖은 None)
fn read_lossless_picture(bytes: &[u8]) -> Option<LosslessPicture> {
    // 1. PNG: IDAT 앞의 IHDR 크기, acTL 은 애니메이션
    let mut at = PNG_SIGNATURE.len();
    let mut pixels = None;
    while bytes.starts_with(PNG_SIGNATURE)
        && let Some(head) = bytes.get(at..at + 8)
    {
        let name = &head[4..8];
        if name == b"acTL" {
            return None;
        }
        if name == b"IDAT" {
            return Some(LosslessPicture {
                is_png: true,
                pixels: pixels?,
            });
        }
        if name == b"IHDR" {
            let size = bytes.get(at + 8..at + 16)?;
            let width = u32::from_be_bytes([size[0], size[1], size[2], size[3]]);
            let height = u32::from_be_bytes([size[4], size[5], size[6], size[7]]);
            pixels = Some(u64::from(width) * u64::from(height));
        }
        at += u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize + 12;
    }

    // 2. WebP: 최상위 VP8L 청크 (애니메이션 프레임은 ANMF 안이라 제외)
    if !bytes.starts_with(b"RIFF") || bytes.get(8..12) != Some(b"WEBP") {
        return None;
    }
    let mut at = 12;
    while let Some(head) = bytes.get(at..at + 8) {
        if head.starts_with(b"VP8L") {
            // 서명 1 바이트 뒤 14 비트씩 너비·높이 (1 뺀 값)
            let body = bytes.get(at + 9..at + 13)?;
            let bits = u32::from_le_bytes([body[0], body[1], body[2], body[3]]);
            let width = u64::from(bits & 0x3FFF) + 1;
            let height = u64::from((bits >> 14) & 0x3FFF) + 1;
            return Some(LosslessPicture {
                is_png: false,
                pixels: width * height,
            });
        }
        let length = u32::from_le_bytes([head[4], head[5], head[6], head[7]]) as usize;
        at += 8 + length + (length & 1);
    }
    None
}
#[cfg(test)]
mod tests {
    use super::super::make_temp_dir;
    use super::*;
    use std::process::Command;

    // 두 쪽 텍스트 PDF (PDF 1.4 리터럴)
    fn write_two_page_pdf(path: &Path) {
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_string(),
        ];
        for contents in [5, 6] {
            objects.push(format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Resources << /Font << /F1 7 0 R >> >> /Contents {contents} 0 R >>"
            ));
        }
        for label in ["First page", "Second page"] {
            let stream = format!("BT /F1 18 Tf 40 100 Td ({label}) Tj ET");
            objects.push(format!(
                "<< /Length {} >>\nstream\n{stream}\nendstream",
                stream.len()
            ));
        }
        objects.push("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string());
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (number, body) in (1..).zip(&objects) {
            offsets.push(pdf.len());
            pdf.extend_from_slice(format!("{number} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        let xref_offset = pdf.len();
        let entries: String = offsets
            .iter()
            .map(|offset| format!("{offset:010} 00000 n \n"))
            .collect();
        let size = objects.len() + 1;
        pdf.extend_from_slice(
            format!(
                "xref\n0 {size}\n0000000000 65535 f \n{entries}trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n"
            )
            .as_bytes(),
        );
        std::fs::write(path, pdf).unwrap();
    }
    // PNG 서명, IHDR, IDAT 머리에 길이를 채운 바이트
    fn create_png_bytes(width: u32, height: u32, length: usize) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1A\n\0\0\0\x0DIHDR".to_vec();
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(b"\x08\x02\0\0\0CRC_\0\0\0\0IDAT");
        bytes.resize(length, 0);
        bytes
    }
    // VP8L 머리에 길이를 채운 바이트
    fn create_webp_bytes(width: u32, height: u32, length: usize) -> Vec<u8> {
        let mut bytes = b"RIFF\0\0\0\0WEBPVP8L\x10\0\0\0\x2F".to_vec();
        bytes.extend_from_slice(&((width - 1) | ((height - 1) << 14)).to_le_bytes());
        bytes.resize(length, 0);
        bytes
    }
    // 64x64 단색 PNG 와 무손실 WebP (magick 미설치 시 false)
    fn write_flat_pictures(png: &Path, webp: &Path) -> bool {
        Command::new("magick")
            .args(["-size", "64x64", "xc:orange"])
            .arg(png)
            .status()
            .is_ok_and(|status| status.success())
            && Command::new("magick")
                .arg(png)
                .args(["-define", "webp:lossless=true"])
                .arg(webp)
                .status()
                .is_ok_and(|status| status.success())
    }

    #[test]
    fn page_ranges_parse_single_and_span() {
        assert_eq!(parse_pages("2"), Ok((2, 2)));
        assert_eq!(parse_pages("1-5"), Ok((1, 5)));
        assert_eq!(parse_pages("3-3"), Ok((3, 3)));
        for invalid in ["0", "5-2", "a", ""] {
            assert_eq!(
                parse_pages(invalid),
                Err(PAGES_FORMAT_ERROR.to_string()),
                "{invalid}"
            );
        }
    }
    #[test]
    fn avif_converts_to_webp() {
        let dir = make_temp_dir("rust-fs-mcp-convert-avif");
        let png = dir.join("source.png");
        let avif = dir.join("시험.avif");
        // magick 미설치 시 생략
        let made = Command::new("magick")
            .args(["-size", "4x4", "xc:red"])
            .arg(&png)
            .status()
            .is_ok_and(|status| status.success())
            && Command::new("magick")
                .arg(&png)
                .arg(&avif)
                .status()
                .is_ok_and(|status| status.success());
        if !made {
            eprintln!("skip avif_converts_to_webp: magick not available");
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        let webp = image_to_webp(&avif, "avif");
        std::fs::remove_dir_all(&dir).ok();
        let webp = webp.unwrap();
        assert!(
            webp.starts_with(b"RIFF"),
            "{:?}",
            &webp[..webp.len().min(16)]
        );
        assert_eq!(
            image_to_webp(&avif, "svg"),
            Err("unsupported image type: svg".to_string())
        );
    }
    // 1. 가벼운 사본 후보의 헤더 판정 ----------------------------------------------
    #[test]
    fn lossless_picture_headers_give_pixels() {
        // 1. 정지 PNG 와 무손실 WebP
        let mut extended = b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\x20\0\0\0\x03\0\0\x01\0\0".to_vec();
        extended.extend_from_slice(b"ICCP\x03\0\0\0abc\0");
        extended.extend_from_slice(&create_webp_bytes(4, 2, 30)[12..]);
        for (bytes, is_png, pixels) in [
            (create_png_bytes(300, 200, 64), true, 60_000),
            (create_webp_bytes(300, 200, 64), false, 60_000),
            (extended, false, 8),
        ] {
            let picture = read_lossless_picture(&bytes).unwrap();
            assert_eq!((picture.is_png, picture.pixels), (is_png, pixels));
        }

        // 2. 후보 밖: 애니메이션, 손실 WebP, JPEG, GIF, 잘린 머리
        let mut animated_png = create_png_bytes(3, 2, 33);
        animated_png.extend_from_slice(b"\0\0\0\x08acTL\0\0\0\x02\0\0\0\0CRC_");
        for bytes in [
            animated_png,
            b"RIFF\0\0\0\0WEBPVP8 \x04\0\0\0abcd".to_vec(),
            b"RIFF\0\0\0\0WEBPVP8X\x0A\0\0\0\x02\0\0\0\x03\0\0\x01\0\0ANIM\x06\0\0\0abcdef"
                .to_vec(),
            b"\xFF\xD8\xFF\xE0\0\x10JFIF".to_vec(),
            b"GIF89a\x01\0\x01\0".to_vec(),
            b"\x89PNG\r\n\x1A\n\0\0".to_vec(),
            b"RIFF\0\0\0\0WEBPVP8L\x10\0\0\0".to_vec(),
        ] {
            assert!(read_lossless_picture(&bytes).is_none(), "{bytes:?}");
        }
    }
    // 2. 가벼운 사본의 크기·밀도 경계 ----------------------------------------------
    #[test]
    fn light_copy_starts_above_size_and_density_limits() {
        // 1. 단색 원본 (magick 미설치 시 생략)
        let dir = make_temp_dir("rust-fs-mcp-convert-light");
        let png = dir.join("flat.png");
        let webp = dir.join("flat.webp");
        if !write_flat_pictures(&png, &webp) {
            eprintln!("skip light_copy_starts_above_size_and_density_limits: magick not available");
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        // 2. 무손실 WebP: 크기와 밀도의 경계 (1000x1000 에 400,000 바이트가 0.4)
        let at_size = light_image(&webp, &create_webp_bytes(64, 64, 300_000));
        let above_size = light_image(&webp, &create_webp_bytes(64, 64, 300_001));
        let at_density = light_image(&webp, &create_webp_bytes(1000, 1000, 400_000));
        let above_density = light_image(&webp, &create_webp_bytes(1000, 1000, 400_001));
        assert!(at_size.is_none());
        assert!(above_size.unwrap().is_lossy);
        assert!(at_density.is_none());
        assert!(above_density.unwrap().is_lossy);

        // 3. PNG: 파일이 커도 단색이면 무손실
        let packed = light_image(&png, &create_png_bytes(1000, 1000, 300_001));
        let stored = light_image(&png, &create_png_bytes(1000, 1000, 3_000_000));
        assert!(!packed.unwrap().is_lossy);
        assert!(!stored.unwrap().is_lossy);

        // 4. 원본보다 작지 않은 사본은 쓰지 않음
        let noise = dir.join("noise.webp");
        let is_made = Command::new("magick")
            .args([
                "-size", "900x900", "xc:gray", "-seed", "7", "+noise", "Random",
            ])
            .args(["-depth", "8", "-define", "webp:lossless=true"])
            .arg(&noise)
            .status()
            .is_ok_and(|status| status.success());
        assert!(is_made);
        assert!(light_image(&noise, &create_webp_bytes(64, 64, 300_001)).is_none());

        // 5. 읽을 수 없는 원본은 사본 없음
        let failed = light_image(&dir.join("gone.png"), &create_png_bytes(64, 64, 300_001));
        assert!(failed.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
    #[test]
    fn pdf_page_range_extracts_only_that_page() {
        let dir = make_temp_dir("rust-fs-mcp-convert-pdf");
        let pdf = dir.join("two.pdf");
        write_two_page_pdf(&pdf);
        let extracted = pdf_text(&pdf, Some((2, 2)));
        std::fs::remove_dir_all(&dir).ok();
        // pdftotext 미설치 시 생략
        if let Err(error) = &extracted
            && error.starts_with("pdftotext not found")
        {
            eprintln!("skip pdf_page_range_extracts_only_that_page: {error}");
            return;
        }
        let text = extracted.unwrap();
        assert!(text.contains("--- page 2 ---"), "{text}");
        assert!(text.contains("Second page"), "{text}");
        assert!(!text.contains("First page"), "{text}");
        assert!(!text.contains("--- page 1 ---"), "{text}");
    }
}

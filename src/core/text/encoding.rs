//! encoding.rs
//! core::text::encoding
//!
//! Text decoding for non-UTF-8 sources (UTF-16 with BOM, EUC-KR/CP949 fallback) plus the matching
//! re-encoding used by edits, so a legacy file keeps its original byte encoding after a change.
//!

use encoding_rs::{EUC_KR, Encoding, UTF_8, UTF_16BE, UTF_16LE};
use std::borrow::Cow;
use std::cell::OnceCell;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

// 줄만으로 판정이 안 될 때 전체를 읽는 파일 크기 상한
const PROBE_MAX_BYTES: u64 = 16 * 1024 * 1024;
// 이진 판정 앞부분
pub const SNIFF_BYTES: usize = 8 * 1024;
// NUL 이 섞인 글의 판정 폭과 NUL 구간당 최소 글자 바이트
const NUL_WINDOW_BYTES: usize = 64 * 1024;
const TEXT_BYTES_PER_GAP: usize = 8;
// 깨진 글자 하나당 최소 글자 수 (실측: 글 0.4% 이하, 이진 1.9% 이상)
const TEXT_CHARS_PER_BROKEN: usize = 100;
// 기호를 빼야 통과하는 글의 최소 한글 글자 수
const MIN_PROOF_SYLLABLES: usize = 3;

// 1. Decoded text -------------------------------------------------------------
pub struct DecodedText {
    pub text: String,
    pub encoding: &'static Encoding,
    pub bom: bool,
    pub lossy: bool,
}
impl DecodedText {
    // UTF-8 무표기 (기존 응답 형태 유지)
    pub fn legacy_label(&self) -> Option<&'static str> {
        (self.encoding != UTF_8).then(|| self.encoding.name())
    }
}
// 2. Whole-buffer decode ------------------------------------------------------
// 유효 UTF-8 무변환 통과
pub fn decode_bytes(bytes: Vec<u8>) -> DecodedText {
    if let Some((encoding, bom_len)) = Encoding::for_bom(&bytes)
        && encoding != UTF_8
    {
        let (text, had_errors) = encoding.decode_without_bom_handling(&bytes[bom_len..]);
        return DecodedText {
            text: text.into_owned(),
            encoding,
            bom: true,
            lossy: had_errors,
        };
    }
    // BOM 없는 UTF-16 (NUL 포함 UTF-8 판정보다 우선)
    if let Some((encoding, text)) = sniff_utf16(&bytes) {
        return DecodedText {
            text,
            encoding,
            bom: false,
            lossy: false,
        };
    }
    match String::from_utf8(bytes) {
        Ok(text) => DecodedText {
            text,
            encoding: UTF_8,
            bom: false,
            lossy: false,
        },
        Err(error) => {
            let bytes = error.into_bytes();
            if let Some(text) = EUC_KR.decode_without_bom_handling_and_without_replacement(&bytes)
                && looks_korean(&text)
            {
                return DecodedText {
                    text: text.into_owned(),
                    encoding: EUC_KR,
                    bom: false,
                    lossy: false,
                };
            }
            DecodedText {
                text: String::from_utf8_lossy(&bytes).into_owned(),
                encoding: UTF_8,
                bom: false,
                lossy: true,
            }
        }
    }
}
pub fn has_utf16_bom(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])
}
// BOM 또는 무BOM 스니프
pub fn looks_utf16(bytes: &[u8]) -> bool {
    has_utf16_bom(bytes) || sniff_utf16(bytes).is_some()
}
// 잘린 앞부분 표본용: 끝의 홀수 바이트·외톨이 상위 서로게이트를 떼고도 판정
pub fn looks_utf16_prefix(bytes: &[u8]) -> bool {
    let even = bytes.len() & !1;
    looks_utf16(bytes)
        || looks_utf16(&bytes[..even])
        || (even >= 4 && looks_utf16(&bytes[..even - 2]))
}
// 3. Single-line decode -------------------------------------------------------
// EUC-KR 디코딩 여부 동반
pub fn decode_line(bytes: &[u8]) -> (Cow<'_, str>, bool) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(text), false);
    }
    if let Some(text) = EUC_KR.decode_without_bom_handling_and_without_replacement(bytes)
        && looks_korean(&text)
    {
        return (Cow::Owned(text.into_owned()), true);
    }
    (String::from_utf8_lossy(bytes), false)
}
// 줄의 출처
enum LineSource<'a> {
    File(&'a Path),
    Bytes(&'a [u8]),
}
// 기호나 한자뿐인 줄은 출처 전체로 판정
pub struct LineDecoder<'a> {
    source: LineSource<'a>,
    is_euc_kr: OnceCell<bool>,
}
impl<'a> LineDecoder<'a> {
    pub fn for_file(path: &'a Path) -> Self {
        Self {
            source: LineSource::File(path),
            is_euc_kr: OnceCell::new(),
        }
    }
    pub fn for_bytes(bytes: &'a [u8]) -> Self {
        Self {
            source: LineSource::Bytes(bytes),
            is_euc_kr: OnceCell::new(),
        }
    }
    // EUC-KR 디코딩 여부 동반
    pub fn decode<'b>(&self, line: &'b [u8]) -> (Cow<'b, str>, bool) {
        let (text, is_legacy) = decode_line(line);
        if is_legacy || matches!(text, Cow::Borrowed(_)) {
            return (text, is_legacy);
        }
        let is_euc_kr = *self.is_euc_kr.get_or_init(|| {
            let whole = match self.source {
                LineSource::File(path) => fs::metadata(path)
                    .ok()
                    .filter(|metadata| metadata.len() <= PROBE_MAX_BYTES)
                    .and_then(|_| fs::read(path).ok()),
                LineSource::Bytes(bytes) => Some(bytes.to_vec()),
            };
            whole.is_some_and(|bytes| decode_bytes(bytes).encoding == EUC_KR)
        });
        if !is_euc_kr {
            return (text, false);
        }
        (EUC_KR.decode_without_bom_handling(line).0, true)
    }
}
// CP1252·GBK·EUC-JP 오탐 방지: 비ASCII 문자의 절반 이상이 한글일 때만 EUC-KR 채택
fn looks_korean(text: &str) -> bool {
    let mut drawn = 0usize;
    let mut letters = 0usize;
    let mut syllables = 0usize;
    let mut jamo = 0usize;
    for ch in text.chars().filter(|ch| !ch.is_ascii()) {
        if is_drawn(ch) {
            drawn += 1;
            continue;
        }
        letters += 1;
        syllables += usize::from(matches!(ch, '\u{AC00}'..='\u{D7A3}'));
        jamo += usize::from(matches!(ch, '\u{1100}'..='\u{11FF}' | '\u{3130}'..='\u{318F}'));
    }
    let korean = syllables + jamo;
    if korean > 0 && korean * 2 >= letters + drawn {
        return true;
    }

    // 괘선 같은 기호를 빼면 글자의 2/3 이상이 한글
    syllables >= MIN_PROOF_SYLLABLES && syllables * 3 >= letters * 2
}
// 가운뎃점, 줄표, 말줄임, ※, 화살표, 수학, 번호, 괘선, 도형, 전각 공백, 괄호 문자, 단위
fn is_drawn(ch: char) -> bool {
    matches!(
        ch,
        '\u{B7}'
            | '\u{2015}'
            | '\u{2025}'
            | '\u{2026}'
            | '\u{203B}'
            | '\u{2190}'..='\u{22FF}'
            | '\u{2460}'..='\u{26FF}'
            | '\u{3000}'
            | '\u{3200}'..='\u{33FF}'
    )
}
// 양쪽 바이트 순서로 읽어 친숙한 문자(ASCII·한글)가 75% 이상이고 더 많은 쪽, 없으면 0x00 위치 다수결(75%)
// (가 U+AC00, 저 U+C800, 였 U+C600 은 반대쪽 자리에 0x00 을 두어 다수결만으로는 순서가 뒤집힘)
fn sniff_utf16(bytes: &[u8]) -> Option<(&'static Encoding, String)> {
    if bytes.len() < 2 || !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut even_zeros = 0usize;
    let mut odd_zeros = 0usize;
    for position in memchr::memchr_iter(0, bytes) {
        if position % 2 == 0 {
            even_zeros += 1;
        } else {
            odd_zeros += 1;
        }
    }
    let total_zeros = even_zeros + odd_zeros;
    if total_zeros == 0 {
        return None;
    }
    // NUL 이 섞인 유효 UTF-8 ("hello\0") 은 0x00 이 40% 이상일 때만 후보 (ASCII 위주 UTF-16 은 약 50%)
    if total_zeros * 5 < bytes.len() * 2 && std::str::from_utf8(bytes).is_ok() {
        return None;
    }
    let little = familiar_share(bytes, true);
    let big = familiar_share(bytes, false);
    let is_little = if little != big && little.max(big) >= Some(75) {
        little > big
    } else if big.is_some() && even_zeros * 4 >= total_zeros * 3 {
        false
    } else if little.is_some() && odd_zeros * 4 >= total_zeros * 3 {
        true
    } else {
        return None;
    };
    let encoding = if is_little { UTF_16LE } else { UTF_16BE };
    let (text, had_errors) = encoding.decode_without_bom_handling(bytes);
    (!had_errors).then(|| (encoding, text.into_owned()))
}
// ASCII·한글 비율(%), 깨진 서로게이트나 제어 문자가 있으면 None
fn familiar_share(bytes: &[u8], little: bool) -> Option<usize> {
    let units = bytes.as_chunks::<2>().0.iter().map(|&pair| {
        if little {
            u16::from_le_bytes(pair)
        } else {
            u16::from_be_bytes(pair)
        }
    });
    let mut familiar = 0usize;
    let mut total = 0usize;
    for decoded in char::decode_utf16(units) {
        let ch = decoded.ok()?;
        if ch.is_control() && !matches!(ch, '\t' | '\n' | '\r' | '\x0C') {
            return None;
        }
        total += 1;
        familiar += usize::from(
            ch.is_ascii() || matches!(ch, '\u{AC00}'..='\u{D7A3}' | '\u{3130}'..='\u{318F}'),
        );
    }
    (familiar * 100).checked_div(total)
}
// 4. Text with NUL bytes ------------------------------------------------------
// NUL 이 있어도 이진이 아닌 파일
pub enum NulText {
    // BOM 없는 UTF-16
    Utf16(&'static Encoding),
    // 전원 차단 등이 남긴 NUL 구간
    Gaps,
}
// NUL 주변 판정 창
pub fn sniff_nul_text(reader: &mut impl Read, at_start: bool) -> io::Result<Option<NulText>> {
    let mut window = Vec::new();
    let head = reader
        .by_ref()
        .take(SNIFF_BYTES as u64)
        .read_to_end(&mut window)?;

    // 1. BOM 없는 UTF-16 (끝에서 잘린 상위 서로게이트 제외)
    if at_start {
        let even = head & !1;
        let wide = [even, even.saturating_sub(2)]
            .into_iter()
            .map(|len| decode_bytes(window[..len].to_vec()).encoding)
            .find(|encoding| *encoding == UTF_16LE || *encoding == UTF_16BE);
        if let Some(encoding) = wide {
            return Ok(Some(NulText::Utf16(encoding)));
        }
    }

    // 2. NUL 주변의 글 (이진은 앞부분에서 탈락)
    if !holds_text(&window, !at_start, head == SNIFF_BYTES) {
        return Ok(None);
    }
    let rest = (NUL_WINDOW_BYTES - SNIFF_BYTES) as u64;
    reader.take(rest).read_to_end(&mut window)?;
    let is_cut = window.len() == NUL_WINDOW_BYTES;
    Ok(holds_text(&window, !at_start, is_cut).then_some(NulText::Gaps))
}
// 파일의 첫 NUL 위치(원본 바이트) 주변으로 판정
pub fn sniff_nul_at(file: &mut (impl Read + Seek), nul_at: u64) -> io::Result<Option<NulText>> {
    let head = SNIFF_BYTES as u64;
    let start = if nul_at < head { 0 } else { nul_at - head / 2 };
    file.seek(SeekFrom::Start(start))?;
    sniff_nul_text(file, start == 0)
}
// NUL 구간을 뺀 나머지가 거의 다 UTF-8·EUC-KR 글자
fn holds_text(window: &[u8], cut_front: bool, cut_back: bool) -> bool {
    let gaps = window
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
        .count();
    let text: Vec<u8> = window.iter().copied().filter(|byte| *byte != 0).collect();
    if text.len() < gaps * TEXT_BYTES_PER_GAP {
        return false;
    }
    let mut lines: Vec<&[u8]> = text.split(|byte| *byte == b'\n').collect();
    if cut_back {
        lines.pop();
    }
    // 잘린 양끝 줄은 온전한 줄이 절반이 안 될 때만
    let whole = &lines[usize::from(cut_front).min(lines.len())..];
    let whole_bytes: usize = whole.iter().map(|line| line.len() + 1).sum();
    let judged = if whole_bytes * 2 >= text.len() {
        whole
    } else {
        &[text.as_slice()]
    };
    let joined = judged.join(&b'\n');
    let decoder = LineDecoder::for_bytes(&joined);
    let mut chars = 0usize;
    let mut broken = 0usize;
    for line in judged {
        for ch in decoder.decode(line).0.chars() {
            chars += 1;
            let is_text = ch != '\u{FFFD}'
                && (!ch.is_control()
                    || matches!(ch, '\n' | '\t' | '\r' | '\x07' | '\x08' | '\x0C' | '\x1B'));
            broken += usize::from(!is_text);
        }
    }
    chars > 0 && broken * TEXT_CHARS_PER_BROKEN <= chars
}
// 5. Re-encode for writes -----------------------------------------------------
// UTF-16 직접 직렬화 (라이브러리 미지원)
pub fn encode_text<'a>(
    text: &'a str,
    encoding: &'static Encoding,
    bom: bool,
) -> Result<Cow<'a, [u8]>, String> {
    if encoding == UTF_8 {
        return Ok(Cow::Borrowed(text.as_bytes()));
    }
    if encoding == UTF_16LE || encoding == UTF_16BE {
        let little = encoding == UTF_16LE;
        let mut out = Vec::with_capacity(text.len() * 2 + 2);
        if bom {
            out.extend_from_slice(if little { &[0xFF, 0xFE] } else { &[0xFE, 0xFF] });
        }
        for unit in text.encode_utf16() {
            out.extend_from_slice(&if little {
                unit.to_le_bytes()
            } else {
                unit.to_be_bytes()
            });
        }
        return Ok(Cow::Owned(out));
    }
    let (bytes, _, unmappable) = encoding.encode(text);
    if unmappable {
        return Err(format!(
            "text contains characters that {} cannot represent: {}",
            encoding.name(),
            list_unmappable(text, encoding)
        ));
    }
    Ok(Cow::Owned(bytes.into_owned()))
}
// 바꿀 글자를 알 수 있게 처음 몇 개의 문자와 코드
fn list_unmappable(text: &str, encoding: &'static Encoding) -> String {
    const SHOWN_CHARS: usize = 3;
    let mut found: Vec<char> = Vec::new();
    let mut utf8 = [0u8; 4];
    for ch in text.chars().filter(|ch| !ch.is_ascii()) {
        if found.contains(&ch) || !encoding.encode(ch.encode_utf8(&mut utf8)).2 {
            continue;
        }
        found.push(ch);
        if found.len() > SHOWN_CHARS {
            break;
        }
    }
    let mut listed: Vec<String> = found
        .iter()
        .take(SHOWN_CHARS)
        .map(|ch| format!("{ch:?} (U+{:04X})", u32::from(*ch)))
        .collect();
    if found.len() > SHOWN_CHARS {
        listed.push("...".to_string());
    }
    listed.join(", ")
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_euc_kr_when_utf8_is_invalid() {
        let decoded = decode_bytes(vec![0xC7, 0xD1, 0xB1, 0xDB, b'\n']);
        assert_eq!(decoded.text, "한글\n");
        assert_eq!(decoded.legacy_label(), Some("EUC-KR"));
        assert!(!decoded.lossy);
    }
    #[test]
    fn keeps_utf8_untouched() {
        let decoded = decode_bytes("한글 utf8".as_bytes().to_vec());
        assert_eq!(decoded.text, "한글 utf8");
        assert_eq!(decoded.legacy_label(), None);
    }
    #[test]
    fn decodes_utf16_bom_and_round_trips() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "가a\n".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let decoded = decode_bytes(bytes.clone());
        assert_eq!(decoded.text, "가a\n");
        assert!(decoded.bom);
        let encoded = encode_text(&decoded.text, decoded.encoding, decoded.bom).unwrap();
        assert_eq!(encoded.as_ref(), bytes.as_slice());
    }
    #[test]
    fn sniffs_bomless_utf16_with_korean_u_xx00() {
        for big_endian in [false, true] {
            let bytes: Vec<u8> = "가a\r\nb\r\n"
                .encode_utf16()
                .flat_map(|unit| {
                    if big_endian {
                        unit.to_be_bytes()
                    } else {
                        unit.to_le_bytes()
                    }
                })
                .collect();
            assert!(looks_utf16(&bytes), "big_endian={big_endian}");
            let decoded = decode_bytes(bytes.clone());
            assert_eq!(decoded.text, "가a\r\nb\r\n");
            assert!(!decoded.bom);
            let name = if big_endian { "UTF-16BE" } else { "UTF-16LE" };
            assert_eq!(decoded.encoding.name(), name);
            let encoded = encode_text(&decoded.text, decoded.encoding, decoded.bom).unwrap();
            assert_eq!(encoded.as_ref(), bytes.as_slice());
        }
    }
    #[test]
    fn sniffs_bomless_utf16_when_u_xx00_syllables_dominate() {
        let samples = [
            "가가가가\r\n",
            "가\n",
            "저가",
            "였가 저가 a",
            "가a",
            "plain ascii",
            "가격: 100원 (저가)\n",
        ];
        for text in samples {
            for big_endian in [false, true] {
                let bytes: Vec<u8> = text
                    .encode_utf16()
                    .flat_map(|unit| {
                        if big_endian {
                            unit.to_be_bytes()
                        } else {
                            unit.to_le_bytes()
                        }
                    })
                    .collect();
                let decoded = decode_bytes(bytes.clone());
                assert_eq!(decoded.text, text, "big_endian={big_endian}");
                let encoded = encode_text(&decoded.text, decoded.encoding, decoded.bom).unwrap();
                assert_eq!(encoded.as_ref(), bytes.as_slice());
            }
        }
        // 한글이 아닌 글은 0x00 다수결 유지 (京 U+4EAC 는 뒤집으면 한글 U+AC4E)
        let chinese: Vec<u8> = "京都 is 京都, 東京 is 東京\n"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert_eq!(decode_bytes(chinese).encoding, UTF_16BE);
    }
    #[test]
    fn binary_with_nul_is_not_utf16() {
        assert!(!looks_utf16(b"ab\0cd"));
        // NUL 이 섞인 유효 UTF-8 은 UTF-16 으로 읽지 않는다
        assert!(!looks_utf16(b"hello\0"));
        assert!(!looks_utf16(b"foo\0bar\0"));
        assert_eq!(decode_bytes(b"foo\0bar\0".to_vec()).encoding, UTF_8);
        let png_like = [
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H',
            b'D', b'R',
        ];
        assert!(!looks_utf16(&png_like));
    }
    #[test]
    fn euc_kr_round_trip_and_unmappable_rejection() {
        let encoded = encode_text("한글", EUC_KR, false).unwrap();
        assert_eq!(encoded.as_ref(), &[0xC7, 0xD1, 0xB1, 0xDB]);
        assert!(encode_text("🙂", EUC_KR, false).is_err());
    }
    #[test]
    fn western_bytes_valid_in_uhc_are_not_reported_as_korean() {
        // UHC 유효 서구권 바이트 오탐 방지
        let decoded = decode_bytes(vec![b'c', b'a', b'f', 0xE9, 0xE9]);
        assert_eq!(decoded.legacy_label(), None);
        assert!(decoded.lossy);
    }
    #[test]
    fn decode_line_flags_legacy_lines() {
        let (text, legacy) = decode_line(&[0xC7, 0xD1]);
        assert_eq!(text, "한");
        assert!(legacy);
        let (text, legacy) = decode_line(b"plain");
        assert_eq!(text, "plain");
        assert!(!legacy);
    }
    #[test]
    fn drawn_rulers_do_not_hide_korean_text() {
        let ruler = "─".repeat(25);
        for text in [
            format!("/* {ruler} */\n/* 주문 목록 */\nint a = 1;\n/* {ruler} */\n"),
            format!("제1장 {} 3\n※ ㈜가 → ①\n", "·".repeat(20)),
        ] {
            let bytes = encode_text(&text, EUC_KR, false).unwrap().into_owned();
            let decoded = decode_bytes(bytes.clone());
            assert_eq!(decoded.text, text);
            assert_eq!(decoded.encoding, EUC_KR);
            assert!(!decoded.lossy);
        }
        // 한글이 없으면 채택하지 않는다
        let bytes = encode_text(&ruler, EUC_KR, false).unwrap().into_owned();
        assert!(decode_bytes(bytes).lossy);
    }
    #[test]
    fn symbols_alone_do_not_make_other_encodings_korean() {
        let samples: [&[u8]; 4] = [
            // GBK "// 错误……", GBK "■配置■"
            b"// \xB4\xED\xCE\xF3\xA1\xAD\xA1\xAD\n",
            b"\xA1\xF6\xC5\xE4\xD6\xC3\xA1\xF6\n",
            // EUC-JP "△□ 日本", "■■ 設定 ■■"
            b"\xA2\xA4\xA2\xA2 \xC6\xFC\xCB\xDC\n",
            b"\xA2\xA3\xA2\xA3 \xC0\xDF\xC4\xEA \xA2\xA3\xA2\xA3\n",
        ];
        for bytes in samples {
            let decoded = decode_bytes(bytes.to_vec());
            assert!(decoded.lossy, "{}", EUC_KR.decode(bytes).0);
            assert_eq!(decoded.encoding, UTF_8);
        }
    }
    #[test]
    fn unmappable_error_names_the_characters() {
        let error = encode_text("가 — 🙂 — ✅ ❌", EUC_KR, false).unwrap_err();
        assert_eq!(
            error,
            "text contains characters that EUC-KR cannot represent: '—' (U+2014), '🙂' (U+1F642), '✅' (U+2705), ..."
        );
    }
}

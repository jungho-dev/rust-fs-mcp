//! content.rs
//! tools::git::content
//!
//! Runs git commands whose output carries file contents, and decodes that output as UTF-8 or EUC-KR.
//! A patch is read line by line, and a line that reads both ways follows its own file; a blob is read as one file.
//! Several objects are printed by one git run, and every blob in that output is read alone at the size git reports for it.
//!

use super::repo::GIT_TIMEOUT_MS;
use crate::core::encoding::{decode_bytes, decode_line};
use crate::core::external::{ExternalTool, ToolOutput};
use crate::core::process::external::{ByteOutput, run_external_bytes, run_git_with_input};
use std::borrow::Cow;
use std::path::Path;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ObjectKind {
    // 커밋, 폴더, 그 태그
    Text,
    File(usize),
    // 머리글 뒤에 파일이 이어지는 태그
    TaggedFile(usize),
}

// 1. git 실행 -----------------------------------------------------------------
pub(super) fn run_git_patch(cwd: &Path, args: &[String]) -> Result<ToolOutput, String> {
    let timeout = Duration::from_millis(GIT_TIMEOUT_MS);
    let mut output = run_external_bytes(ExternalTool::Git, args, Some(cwd), timeout)?;
    let stdout = decode_patch(std::mem::take(&mut output.stdout));
    Ok(tool_output(output, stdout))
}
// git show 의 객체들 (순서·머리글·출력 상한은 git 실행 한 번의 결과)
pub(super) fn run_git_objects(
    cwd: &Path,
    show: &[String],
    batch_check: &[String],
    names: &[String],
) -> Result<ToolOutput, String> {
    let run = |names: &[String]| {
        let mut args = show.to_vec();
        args.extend_from_slice(names);
        args.push("--".to_string());
        let timeout = Duration::from_millis(GIT_TIMEOUT_MS);
        run_external_bytes(ExternalTool::Git, &args, Some(cwd), timeout)
    };
    let mut output = run(names)?;
    let stdout = std::mem::take(&mut output.stdout);

    // 1. 판독이 갈리지 않는 출력 (NUL 은 BOM 없는 UTF-16 가능)
    let is_plain = std::str::from_utf8(&stdout).is_ok_and(|text| !text.contains('\0'));
    if is_plain || output.status_code.is_some_and(|code| code != 0) {
        return Ok(tool_output(output, decode_patch(stdout)));
    }
    let Some(kinds) = read_object_kinds(cwd, batch_check, names)? else {
        return Ok(tool_output(output, decode_patch(stdout)));
    };

    // 2. 파일마다 앞의 글과 나눈 판독
    let mut text = String::new();
    let mut rest = &stdout[..];
    let mut text_names: Vec<String> = Vec::new();
    let mut has_uncounted = false;
    let mut counted_len = 0;
    for (index, (name, kind)) in names.iter().zip(kinds).enumerate() {
        if !matches!(kind, ObjectKind::File(_)) {
            text_names.push(name.clone());
            has_uncounted = true;
        }
        let (file_len, tagged_len) = match kind {
            ObjectKind::Text => continue,
            ObjectKind::File(len) => (len, 0),
            ObjectKind::TaggedFile(len) => (len, len),
        };
        let mut text_len = 0;
        if has_uncounted && index + 1 == names.len() && !output.stdout_capped {
            text_len = rest.len().saturating_sub(file_len);
        } else if has_uncounted {
            // 파일을 뺀 앞 객체 전체의 출력 (반복한 커밋 생략도 git 과 같음)
            let printed = run(&text_names)?.stdout;
            let added = printed.get(counted_len..).unwrap_or_default();
            // 그 사이 바뀐 객체
            if !rest.starts_with(&added[..added.len().min(rest.len())]) {
                break;
            }
            text_len = added.len().saturating_sub(tagged_len).min(rest.len());
            counted_len = printed.len();
        }
        has_uncounted = false;
        let (before, later) = rest.split_at(text_len);
        let (file, later) = later.split_at(file_len.min(later.len()));
        text += &decode_patch(before.to_vec());
        // 상한에 잘린 파일은 끝 글자가 깨져 줄 단위로 판독
        text += &if file.len() == file_len {
            decode_bytes(file.to_vec()).text
        } else {
            decode_patch(file.to_vec())
        };
        rest = later;
    }
    text += &decode_patch(rest.to_vec());
    Ok(tool_output(output, text))
}
// 객체별 종류와 파일 크기 (파일이 출력되지 않는 범위 조회는 없음)
fn read_object_kinds(
    cwd: &Path,
    batch_check: &[String],
    names: &[String],
) -> Result<Option<Vec<ObjectKind>>, String> {
    // 1. 이름마다 객체와 태그가 가리키는 객체 두 줄
    let mut input = String::new();
    for name in names {
        input += &format!("{name}\n{name}^{{}}\n");
    }
    let timeout = Duration::from_millis(GIT_TIMEOUT_MS);
    let listed = run_git_with_input(batch_check, cwd, timeout, input.into_bytes())?;
    let listed = String::from_utf8_lossy(&listed.stdout);
    let lines: Vec<&str> = listed.lines().collect();
    if lines.len() != names.len() * 2 {
        return Ok(None);
    }

    // 2. 종류 판정
    let mut kinds = Vec::with_capacity(names.len());
    for (name, pair) in names.iter().zip(lines.chunks(2)) {
        let file_len = |line: &str| line.strip_prefix("blob ")?.parse::<usize>().ok();
        let kind = if let Some(len) = file_len(pair[0]) {
            ObjectKind::File(len)
        } else if let Some(len) = file_len(pair[1]).filter(|_| pair[0].starts_with("tag ")) {
            ObjectKind::TaggedFile(len)
        } else {
            ObjectKind::Text
        };
        // 객체 하나가 아닌 이름은 부모 목록(^@) 외에 모두 범위
        let is_range =
            pair[0].ends_with(" missing") && (name.starts_with('^') || !name.ends_with("^@"));
        if is_range {
            return Ok(None);
        }
        kinds.push(kind);
    }
    Ok(Some(kinds))
}
fn tool_output(output: ByteOutput, stdout: String) -> ToolOutput {
    ToolOutput {
        status_code: output.status_code,
        stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        backend: ExternalTool::Git.backend_name(),
        stdout_capped: output.stdout_capped,
    }
}

// 2. 패치 판독 ----------------------------------------------------------------
fn decode_patch(bytes: Vec<u8>) -> String {
    // 1. 유효 UTF-8 무변환 통과
    let bytes = match String::from_utf8(bytes) {
        Ok(text) => return text,
        Err(error) => error.into_bytes(),
    };

    // 2. 파일·커밋 구획별 판독 (내용 줄은 ' ' '+' '-' 로 시작)
    let mut text = String::with_capacity(bytes.len() * 3 / 2);
    let mut section: Vec<&[u8]> = Vec::new();
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if line.starts_with(b"diff --") || line.starts_with(b"commit ") {
            push_section(&section, &mut text);
            section.clear();
        }
        section.push(line);
    }
    push_section(&section, &mut text);
    text
}
fn push_section(lines: &[&[u8]], text: &mut String) {
    // 1. 줄별 판독, 이전·이후 쪽별 EUC-KR 우세
    let mut in_hunk = false;
    let mut legacy_lead = [0i64; 2];
    let mut readings = Vec::with_capacity(lines.len());
    for line in lines {
        let is_hunk_header = line.starts_with(b"@@");
        in_hunk |= is_hunk_header;
        let (reading, is_legacy) = read_line(line, is_hunk_header || !line.ends_with(b"\n"));
        let is_valid = matches!(reading, Cow::Borrowed(_));
        // 3바이트 이상 글자는 EUC-KR 한글과 겹치지 않음
        let is_unicode = is_valid && reading.chars().any(|ch| ch >= '\u{800}');
        let is_unsure = in_hunk && !is_legacy && !is_unicode && !reading.is_ascii();
        let lead = i64::from(is_legacy) - i64::from(is_unicode);
        if in_hunk && !line.starts_with(b"+") {
            legacy_lead[0] += lead;
        }
        if in_hunk && !line.starts_with(b"-") {
            legacy_lead[1] += lead;
        }
        readings.push((reading, is_unsure));
    }

    // 2. 모호한 줄은 같은 쪽의 인코딩
    for (line, (reading, is_unsure)) in lines.iter().zip(readings) {
        let side = usize::from(!line.starts_with(b"-"));
        if !is_unsure || legacy_lead[side] <= 0 {
            text.push_str(&reading);
            continue;
        }
        // 앞에 붙인 한글로 기호·한자 위주 줄도 EUC-KR 판정
        let mut joined = b"\xB0\xA1".repeat(line.len());
        joined.extend_from_slice(line);
        let can_be_cut = line.starts_with(b"@@") || !line.ends_with(b"\n");
        match read_line(&joined, can_be_cut) {
            (legacy, true) => text.push_str(&legacy[line.len() * '가'.len_utf8()..]),
            _ => text.push_str(&reading),
        }
    }
}
// git 은 @@ 줄의 함수 이름을 글자 중간에서도 자름
fn read_line(line: &[u8], can_be_cut: bool) -> (Cow<'_, str>, bool) {
    let body = line.strip_suffix(b"\n").unwrap_or(line);
    let invalid = std::str::from_utf8(body).err().filter(|_| can_be_cut);
    let Some(error) = invalid else {
        return decode_line(line);
    };
    // 끝만 모자란 UTF-8
    if error.error_len().is_none() {
        return (String::from_utf8_lossy(line), false);
    }
    let whole = decode_line(line);
    if whole.1 {
        return whole;
    }
    let (reading, is_legacy) = decode_line(&body[..body.len() - 1]);
    if !is_legacy {
        return whole;
    }
    let end = if body.len() < line.len() { "\n" } else { "" };
    (Cow::Owned(format!("{reading}\u{FFFD}{end}")), true)
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::encoding::encode_text;
    use encoding_rs::EUC_KR;

    // 줄 앞의 `~` 는 EUC-KR 로 저장된 줄
    fn build_patch(lines: &[&str]) -> (Vec<u8>, String) {
        let mut bytes = Vec::new();
        let mut text = String::new();
        for line in lines {
            let plain = line.strip_prefix('~');
            let shown = plain.unwrap_or(line);
            match plain {
                Some(plain) => bytes.extend_from_slice(&encode_text(plain, EUC_KR, false).unwrap()),
                None => bytes.extend_from_slice(shown.as_bytes()),
            }
            bytes.push(b'\n');
            text.push_str(shown);
            text.push('\n');
        }
        (bytes, text)
    }
    #[test]
    fn each_file_of_a_patch_keeps_its_encoding() {
        let cases: [(&str, &[&str]); 6] = [
            (
                "두 인코딩",
                &[
                    "commit 0123",
                    "    fix: 한글 메시지 é",
                    "diff --git a/é.txt b/é.txt",
                    "--- a/é.txt",
                    "+++ b/é.txt",
                    "@@ -1,2 +1,2 @@",
                    "~-가나다 이전\r",
                    "~+가나다 이후\r",
                    "diff --git a/한글.txt b/한글.txt",
                    "@@ -1 +1 @@ 함수 이름",
                    "-가나 é",
                    "+가나 ×",
                ],
            ),
            // `처` 는 UTF-8 로도 유효한 두 바이트
            (
                "짧은 줄",
                &[
                    "diff --git a/a b/a",
                    "@@ -1,2 +1 @@",
                    "~ 가나다",
                    "~+처",
                    "~-천",
                ],
            ),
            (
                "기호·한자 위주",
                &[
                    "diff --git a/a b/a",
                    "@@ -1 +1 @@",
                    "~ 가나다",
                    "~+────── 끝",
                    "~+大韓民國",
                ],
            ),
            (
                "CP949 확장",
                &["diff --git a/a b/a", "@@ -1 +1 @@", "~+똠방각하 펲시콜라"],
            ),
            (
                "인코딩 변환",
                &[
                    "diff --git a/a b/a",
                    "@@ -1,3 +1,3 @@",
                    "~-가나다라",
                    "~-처",
                    "~-나",
                    "+가나다라",
                    "+각도 ° 는",
                    "+é",
                ],
            ),
            (
                "UTF-8 파일의 옛 줄 하나",
                &[
                    "diff --git a/a b/a",
                    "@@ -1,3 +1 @@",
                    " 설명",
                    " 값",
                    "~-가나다",
                    "-é",
                ],
            ),
        ];
        for (name, lines) in cases {
            let (bytes, text) = build_patch(lines);
            assert_eq!(decode_patch(bytes), text, "{name}");
        }
    }
    #[test]
    fn cut_function_names_do_not_change_the_encoding() {
        // UTF-8 줄의 끝 글자 중간 절단
        let mut bytes = "@@ -1 +1 @@ 가나다라마".as_bytes().to_vec();
        bytes.pop();
        bytes.extend_from_slice("\n+가\n".as_bytes());
        assert_eq!(decode_patch(bytes), "@@ -1 +1 @@ 가나다라\u{FFFD}\n+가\n");

        // EUC-KR 줄의 끝 글자 중간 절단
        let (mut bytes, _) = build_patch(&["~@@ -1 +1 @@ 가나다라마"]);
        bytes.truncate(bytes.len() - 2);
        bytes.extend_from_slice(b"\n+ok\n");
        assert_eq!(decode_patch(bytes), "@@ -1 +1 @@ 가나다라\u{FFFD}\n+ok\n");
    }
    #[test]
    fn other_bytes_stay_lossy() {
        let bytes = b"diff --git a/a b/a\n@@ -1 +1 @@\n-caf\xE9 na\xEFve\n+\xFF\xFE\x01\n".to_vec();
        let expected = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(decode_patch(bytes), expected);
    }
}

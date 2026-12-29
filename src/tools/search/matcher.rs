//! matcher.rs
//! tools::search::matcher
//!
//! Linear (regex) and backtracking (fancy-regex) grep matchers plus smart-case pattern analysis.
//!

use grep_matcher::{LineTerminator, Match, Matcher, NoCaptures, NoError};
use regex_syntax::ast::{self, Ast, ClassSetItem};
use regex_syntax::hir::{Class, HirKind, Look};
use std::borrow::Cow;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};

const FANCY_BACKTRACK_LIMIT: usize = 1_000_000;
const FANCY_BACKTRACKS_PER_BYTE: usize = 16;
static CARRIAGE_ESCAPE: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"\r|\\(?:r|x0[dD]|u000[dD]|U0000000[dD]|[xuU]\{0*[dD]\})").unwrap()
});

// 1. Smart-case analysis ------------------------------------------------------
// 패턴의 리터럴 글자 유무
#[derive(Default)]
struct CaseScan {
    literal: bool,
    uppercase: bool,
}
impl ast::Visitor for CaseScan {
    type Output = Self;
    type Err = Infallible;
    fn finish(self) -> Result<Self, Infallible> {
        Ok(self)
    }
    fn visit_pre(&mut self, node: &Ast) -> Result<(), Infallible> {
        if let Ast::Literal(literal) = node {
            self.literal = true;
            self.uppercase |= literal.c.is_uppercase();
        }
        Ok(())
    }
    fn visit_class_set_item_pre(&mut self, item: &ClassSetItem) -> Result<(), Infallible> {
        let (start, end) = match item {
            ClassSetItem::Literal(literal) => (literal.c, literal.c),
            ClassSetItem::Range(range) => (range.start.c, range.end.c),
            _ => return Ok(()),
        };
        self.literal = true;
        self.uppercase |= start.is_uppercase() || end.is_uppercase();
        Ok(())
    }
}
// 패턴이 직접 적은 CR (\r, \x0D, 원문)
struct CarriageScan(bool);
impl ast::Visitor for CarriageScan {
    type Output = bool;
    type Err = Infallible;
    fn finish(self) -> Result<bool, Infallible> {
        Ok(self.0)
    }
    fn visit_pre(&mut self, node: &Ast) -> Result<(), Infallible> {
        self.0 |= matches!(node, Ast::Literal(literal) if literal.c == '\r');
        Ok(())
    }
    fn visit_class_set_item_pre(&mut self, member: &ClassSetItem) -> Result<(), Infallible> {
        self.0 |= match member {
            ClassSetItem::Literal(literal) => literal.c == '\r',
            ClassSetItem::Range(range) => [range.start.c, range.end.c].contains(&'\r'),
            _ => false,
        };
        Ok(())
    }
}
fn names_carriage(pattern: &str, literal: bool) -> bool {
    if literal {
        return pattern.contains('\r');
    }
    match ast::parse::Parser::new().parse(pattern) {
        Ok(tree) => ast::visit(&tree, CarriageScan(false)).is_ok_and(|named| named),
        // lookaround 문법
        Err(_) => CARRIAGE_ESCAPE.is_match(&pattern.replace(r"\\", "")),
    }
}
// smart-case 대소문자 구분 판정 (rg -S 동일)
pub(super) fn has_uppercase_literal(pattern: &str, literal: bool) -> bool {
    if literal {
        return pattern.chars().any(char::is_uppercase);
    }

    // 1. 리터럴 없는 패턴도 구분 (\p{Lu})
    if let Ok(tree) = ast::parse::Parser::new().parse(pattern) {
        let Ok(scan) = ast::visit(&tree, CaseScan::default());
        return scan.uppercase || !scan.literal;
    }

    // 2. lookaround 문법은 rg -P 판정 (이스케이프 다음 한 글자 제외)
    let mut escaped = false;
    pattern.chars().any(|ch| {
        let skipped = std::mem::take(&mut escaped);
        escaped = ch == '\\' && !skipped;
        !skipped && ch.is_uppercase()
    })
}

// 2. regex(bytes) -> grep Matcher adapter -------------------------------------
// rg와 동일하게 라인 지향 ^/$ 매칭을 위해 (?m)을 상시 켠다. 기본에서는 `.`이 개행을
// 매치하지 않아 매치가 한 줄 안에 갇히고, multiline 옵션이 (?s)로 줄 경계를 연다.
#[derive(Clone, Debug)]
pub(crate) struct RegexAdapter {
    pub(crate) regex: regex::bytes::Regex,
    // 줄 단위 검색에서 CRLF 종결 CR 제외
    pub(super) hides_cr: bool,
    // 버퍼 단위 탐색 적격 (fast line path)
    pub(super) line_bound: bool,
}
impl Matcher for RegexAdapter {
    type Captures = NoCaptures;
    type Error = NoError;
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        let line = match haystack.split_last() {
            Some((b'\r', line)) if self.hides_cr && at < haystack.len() => line,
            _ => haystack,
        };
        let found = self.regex.find_at(line, at);
        Ok(found.map(|found| Match::new(found.start(), found.end())))
    }
    fn new_captures(&self) -> Result<NoCaptures, NoError> {
        Ok(NoCaptures::new())
    }
    fn line_terminator(&self) -> Option<LineTerminator> {
        self.line_bound.then(|| LineTerminator::byte(b'\n'))
    }
}
// backtracking 엔진이 포기한 검색 수 (복제본·스레드 합산)
#[derive(Debug, Default)]
pub(super) struct GivenUp {
    pub(super) lines: AtomicUsize,
    pub(super) files: AtomicUsize,
}
// multiline 검색 중인 파일의 검증된 사본
struct SearchedText {
    start: usize,
    text: String,
}
// linear engine이 문법으로만 인지하고 실행은 못 하는 lookaround/backreference 전용 backtracking
// 어댑터. 비UTF-8 바이트는 줄을 버리지 않고 알 수 없는 한 글자로 본다.
pub(crate) struct FancyAdapter {
    pub(crate) regex: fancy_regex::Regex,
    pub(super) hides_cr: bool,
    pub(super) given_up: Arc<GivenUp>,
    opts: PatternOpts,
    searched: Mutex<Option<SearchedText>>,
}
impl Clone for FancyAdapter {
    fn clone(&self) -> Self {
        Self {
            regex: self.regex.clone(),
            hides_cr: self.hides_cr,
            given_up: Arc::clone(&self.given_up),
            opts: self.opts,
            searched: Mutex::new(None),
        }
    }
}
impl FancyAdapter {
    // backtrack 한도 초과 등 런타임 오류는 Err
    fn search(&self, text: &str, at: usize) -> Result<Option<Match>, fancy_regex::Error> {
        // 1. 빈 매치 뒤 한 바이트 전진한 위치 보정
        let at = text.ceil_char_boundary(at);
        let mut found = self.regex.find_from_pos(text, at);

        // 2. 시작 위치마다 한도를 쓰는 긴 본문은 길이 비례 한도로 재시도
        let limit = text.len().saturating_mul(FANCY_BACKTRACKS_PER_BYTE);
        if found.is_err() && limit > FANCY_BACKTRACK_LIMIT {
            let crlf = self.hides_cr || self.opts.multiline;
            let retry = fancy_builder(self.regex.as_str(), &self.opts, limit, crlf).build()?;
            found = retry.find_from_pos(text, at);
        }
        Ok(found?.map(|found| Match::new(found.start(), found.end())))
    }
}
impl Matcher for FancyAdapter {
    type Captures = NoCaptures;
    type Error = NoError;
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        // 1. 줄 단위
        if !self.opts.multiline {
            let line = match haystack.split_last() {
                Some((b'\r', line)) if self.hides_cr && at < haystack.len() => line,
                _ => haystack,
            };
            let found = self.search(&mask_invalid_utf8(line), at);
            return Ok(found.unwrap_or_else(|_| {
                self.given_up.lines.fetch_add(1, Ordering::Relaxed);
                None
            }));
        }

        // 2. multiline: 매치마다 파일 뒷부분만 다시 넘어오므로 첫 호출의 사본 재사용
        let mut searched = self.searched.lock().unwrap();
        let start = haystack.as_ptr().addr();
        let begins = searched.is_none();
        let file = searched.get_or_insert_with(|| SearchedText {
            start,
            text: mask_invalid_utf8(haystack).into_owned(),
        });
        let offset = start.wrapping_sub(file.start);
        let resumes = start > file.start && offset + haystack.len() == file.text.len();

        // 3. 파일 본문이 아닌 조각 (긴 줄 절단)
        if !begins && !resumes {
            return Ok(self
                .search(&mask_invalid_utf8(haystack), at)
                .unwrap_or(None));
        }

        // 4. 파일 좌표를 호출 조각 좌표로 환산
        let found = self.search(&file.text, offset + at).unwrap_or_else(|_| {
            self.given_up.files.fetch_add(1, Ordering::Relaxed);
            None
        });
        Ok(found.map(|found| Match::new(found.start() - offset, found.end() - offset)))
    }
    fn new_captures(&self) -> Result<NoCaptures, NoError> {
        Ok(NoCaptures::new())
    }
    // Searcher는 파일마다 검색 시작 시에만 호출: 이전 파일 사본 폐기
    fn line_terminator(&self) -> Option<LineTerminator> {
        *self.searched.lock().unwrap() = None;
        None
    }
}
// 비UTF-8 바이트를 DEL로 대체 (길이·위치 유지)
fn mask_invalid_utf8(haystack: &[u8]) -> Cow<'_, str> {
    if let Ok(text) = std::str::from_utf8(haystack) {
        return Cow::Borrowed(text);
    }
    let mut text = String::with_capacity(haystack.len());
    for chunk in haystack.utf8_chunks() {
        text.push_str(chunk.valid());
        text.extend(std::iter::repeat_n('\x7F', chunk.invalid().len()));
    }
    Cow::Owned(text)
}
// linear/backtracking 두 엔진을 한 검색 경로로 흘려보내는 래퍼. 대다수는 linear(빠름)로 가고
// lookaround/backreference를 쓰는 패턴만 fancy(backtracking)로 라우팅된다.
#[derive(Clone)]
pub(crate) enum SearchMatcher {
    Linear(RegexAdapter),
    Fancy(FancyAdapter),
}
impl Matcher for SearchMatcher {
    type Captures = NoCaptures;
    type Error = NoError;
    fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
        match self {
            SearchMatcher::Linear(matcher) => matcher.find_at(haystack, at),
            SearchMatcher::Fancy(matcher) => matcher.find_at(haystack, at),
        }
    }
    fn new_captures(&self) -> Result<NoCaptures, NoError> {
        Ok(NoCaptures::new())
    }
    fn line_terminator(&self) -> Option<LineTerminator> {
        match self {
            SearchMatcher::Linear(matcher) => matcher.line_terminator(),
            SearchMatcher::Fancy(matcher) => matcher.line_terminator(),
        }
    }
}
// 3. Pattern compilation ------------------------------------------------------
// 패턴 컴파일 옵션: literal=rg -F, word_match=rg -w, multiline=rg -U(+dot-all) 대응.
#[derive(Clone, Copy)]
pub(super) struct PatternOpts {
    pub(super) ignore_case: bool,
    pub(super) literal: bool,
    pub(super) multiline: bool,
    pub(super) word_match: bool,
}
// wordMatch 래퍼 의존 문법 차단 (단독 검증 우선)
pub(super) fn build_matcher(
    pattern: &str,
    opts: &PatternOpts,
    force_literal: bool,
) -> Result<RegexAdapter, regex::Error> {
    let escaped = opts.literal || force_literal;
    let body = if escaped {
        regex::escape(pattern)
    } else {
        pattern.to_string()
    };
    // CR을 적은 줄 단위 패턴은 rg 기본과 같이 LF만 줄 끝
    let crlf = opts.multiline || !names_carriage(pattern, escaped);
    let compile = |source: &str| {
        regex::bytes::RegexBuilder::new(source)
            .case_insensitive(opts.ignore_case)
            .multi_line(true)
            .crlf(crlf)
            .dot_matches_new_line(opts.multiline)
            .build()
    };
    // 패턴 본문 기준 적격 판정
    let line_bound = !opts.multiline && suits_buffer_search(&body, opts, crlf);
    let adapt = |regex: regex::bytes::Regex| RegexAdapter {
        regex,
        hides_cr: crlf && !opts.multiline,
        line_bound,
    };

    // 1. 패턴 단독 검증 (이스케이프 본문 제외)
    if !opts.word_match {
        return compile(&body).map(adapt);
    }
    if !escaped {
        compile(&body)?;
    }

    // 2. rg -w 래핑 ((?x) 주석 개행 종료)
    let wrapped = format!(r"\b{{start-half}}(?:{body})\b{{end-half}}");
    let regex = match compile(&wrapped) {
        Err(_) if body.contains('#') => {
            let closed = format!("\\b{{start-half}}(?:{body}\n)\\b{{end-half}}");
            compile(&closed)
        }
        wrapped => wrapped,
    }?;
    Ok(adapt(regex))
}
// 버퍼 단위 탐색 적격 판정
fn suits_buffer_search(source: &str, opts: &PatternOpts, crlf: bool) -> bool {
    // 1. 컴파일 동일 플래그 HIR
    let parsed = regex_syntax::ParserBuilder::new()
        .utf8(false)
        .case_insensitive(opts.ignore_case)
        .multi_line(true)
        .crlf(crlf)
        .dot_matches_new_line(opts.multiline)
        .build()
        .parse(source);
    let Ok(hir) = parsed else {
        return false;
    };

    // 2. 줄 끝 글자 소비와 줄 밖 문맥 의존 탐지
    let line_ends = if crlf { "\r\n" } else { "\n" };
    let mut pending = vec![&hir];
    while let Some(node) = pending.pop() {
        let line_bound = match node.kind() {
            HirKind::Empty => true,
            HirKind::Literal(literal) => !line_ends.bytes().any(|end| literal.0.contains(&end)),
            HirKind::Class(Class::Unicode(class)) => !class.ranges().iter().any(|range| {
                let span = range.start()..=range.end();
                line_ends.chars().any(|end| span.contains(&end))
            }),
            HirKind::Class(Class::Bytes(class)) => !class.ranges().iter().any(|range| {
                let span = range.start()..=range.end();
                line_ends.bytes().any(|end| span.contains(&end))
            }),
            // 같은 방식의 줄 앵커·양쪽 단어 경계만 동치
            HirKind::Look(Look::StartCRLF | Look::EndCRLF) => crlf,
            HirKind::Look(Look::StartLF | Look::EndLF) => !crlf,
            HirKind::Look(look) => matches!(
                look,
                Look::WordAscii
                    | Look::WordUnicode
                    | Look::WordStartAscii
                    | Look::WordEndAscii
                    | Look::WordStartUnicode
                    | Look::WordEndUnicode
            ),
            HirKind::Repetition(repetition) => {
                pending.push(&repetition.sub);
                true
            }
            HirKind::Capture(capture) => {
                pending.push(&capture.sub);
                true
            }
            HirKind::Concat(parts) | HirKind::Alternation(parts) => {
                pending.extend(parts);
                true
            }
        };
        if !line_bound {
            return false;
        }
    }
    // 빈 매치의 rg -w 경계는 CR과 LF 사이에서 성립
    if opts.word_match && hir.properties().minimum_len() == Some(0) {
        return false;
    }
    if !opts.word_match && !hir.properties().look_set().contains_word_unicode() {
        return true;
    }

    // 3. 유니코드 단어 경계의 접두 리터럴 요구 (비ASCII DFA 이탈)
    let prefixes = regex_syntax::hir::literal::Extractor::new().extract(&hir);
    prefixes.literals().is_some_and(|literals| {
        !literals.is_empty() && literals.iter().all(|literal| !literal.is_empty())
    })
}
// backtracking 엔진 옵션 (인라인 접두 없음, 오류 위치 = 사용자 패턴 위치)
fn fancy_builder(
    source: &str,
    opts: &PatternOpts,
    backtrack_limit: usize,
    crlf: bool,
) -> fancy_regex::RegexBuilder {
    let mut builder = fancy_regex::RegexBuilder::new(source);
    builder
        .multi_line(true)
        .crlf(crlf)
        .case_insensitive(opts.ignore_case)
        .dot_matches_new_line(opts.multiline)
        .backtrack_limit(backtrack_limit);
    builder
}
// backtracking 엔진(fancy-regex) 컴파일: lookaround/backreference 지원.
// 폭주는 격리 워커 kill이 상한.
pub(super) fn build_fancy_matcher(
    pattern: &str,
    opts: &PatternOpts,
) -> Result<FancyAdapter, fancy_regex::Error> {
    let crlf = opts.multiline || !names_carriage(pattern, false);
    let build = |source: &str| fancy_builder(source, opts, FANCY_BACKTRACK_LIMIT, crlf).build();
    let adapt = |regex: fancy_regex::Regex| FancyAdapter {
        regex,
        hides_cr: crlf && !opts.multiline,
        given_up: Arc::default(),
        opts: *opts,
        searched: Mutex::new(None),
    };

    // 1. 패턴 단독 검증
    let alone = build(pattern)?;
    if !opts.word_match {
        return Ok(adapt(alone));
    }

    // 2. rg -w 래핑 ((?x) 주석 개행 종료)
    let wrapped = format!(r"\b{{start-half}}(?:{pattern})\b{{end-half}}");
    let regex = match build(&wrapped) {
        Err(_) if pattern.contains('#') => {
            let closed = format!("\\b{{start-half}}(?:{pattern}\n)\\b{{end-half}}");
            build(&closed)
        }
        wrapped => wrapped,
    }?;
    Ok(adapt(regex))
}
// linear engine(Rust regex)이 문법으로는 인지하지만 실행하지 못하는 구문 판별. 이때의 리터럴
// 폴백은 패턴 텍스트 자체를 찾는 오검색이라 대신 fancy 라우팅 또는 크기 초과 거절로 분기한다.
pub(super) enum Unsupported {
    Fancy,
    TooBig(usize),
}
pub(super) fn classify_unsupported(error: &regex::Error) -> Option<Unsupported> {
    if let regex::Error::CompiledTooBig(limit) = error {
        return Some(Unsupported::TooBig(*limit));
    }
    let text = error.to_string();
    if text.contains("look-around") || text.contains("backreference") {
        return Some(Unsupported::Fancy);
    }
    None
}
// fancy 패턴 자체 오류 판별 (크기 초과·미지원·런타임 제외)
pub(super) fn is_fancy_syntax_error(error: &fancy_regex::Error) -> bool {
    use fancy_regex::{CompileError, Error, ParseError};
    match error {
        // 엔진 한계 (중첩 64단·인라인 u 전환)
        Error::ParseError(
            _,
            ParseError::RecursionExceeded | ParseError::ChangingUnicodeModeUnsupported,
        ) => false,
        Error::ParseError(..) => true,
        Error::CompileError(compile) => match compile.as_ref() {
            // 위임 regex 문법 오류만 (크기 상한 제외)
            CompileError::InnerError(inner) => inner.syntax_error().is_some(),
            CompileError::InvalidGroupName
            | CompileError::InvalidGroupNameBackref(_)
            | CompileError::InvalidBackref(_)
            | CompileError::NamedBackrefOnly
            | CompileError::SubroutineCallTargetNotFound(..)
            | CompileError::LeftRecursiveSubroutineCall(_)
            | CompileError::NeverEndingRecursion => true,
            _ => false,
        },
        _ => false,
    }
}
// regex 파스 오류는 캐럿 포함 다중 줄이라 마지막 "error: ..." 요지만 라벨에 싣는다.
pub(super) fn parse_error_gist(error: &regex::Error) -> String {
    let text = error.to_string();
    text.lines()
        .rev()
        .find_map(|line| line.strip_prefix("error: "))
        .unwrap_or("regex parse error")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // find_at 호출 계수 래퍼
    struct CountingMatcher {
        adapter: RegexAdapter,
        calls: std::cell::Cell<usize>,
    }
    impl Matcher for CountingMatcher {
        type Captures = NoCaptures;
        type Error = NoError;
        fn find_at(&self, haystack: &[u8], at: usize) -> Result<Option<Match>, NoError> {
            self.calls.set(self.calls.get() + 1);
            self.adapter.find_at(haystack, at)
        }
        fn new_captures(&self) -> Result<NoCaptures, NoError> {
            Ok(NoCaptures::new())
        }
        fn line_terminator(&self) -> Option<LineTerminator> {
            self.adapter.line_terminator()
        }
    }

    #[test]
    fn line_bound_matcher_searches_each_buffer_once() {
        let opts = PatternOpts {
            ignore_case: false,
            literal: false,
            multiline: false,
            word_match: false,
        };
        let haystack = "hay line\r\n".repeat(500);
        for (line_bound, calls) in [(true, 1), (false, 500)] {
            let mut adapter = build_matcher("needle", &opts, false).unwrap();
            assert!(adapter.line_bound);
            adapter.line_bound = line_bound;
            let counting = CountingMatcher {
                adapter,
                calls: std::cell::Cell::new(0),
            };
            grep_searcher::Searcher::new()
                .search_slice(
                    &counting,
                    haystack.as_bytes(),
                    grep_searcher::sinks::UTF8(|_, _| Ok(true)),
                )
                .unwrap();
            assert_eq!(counting.calls.get(), calls, "{line_bound}");
        }
    }
    #[test]
    fn smart_case_follows_rg_literal_rule() {
        for pattern in [
            r"\p{Lu}foo",
            r"\pLfoo",
            r"(?P<Name>x)",
            r"(?<Name>x)",
            r"(?U)abc",
            r"\Wfoo",
            r"\Wfoo(?=x)",
        ] {
            assert!(!has_uppercase_literal(pattern, false), "{pattern}");
        }
        for pattern in [
            "Foo",
            r"(?<=A)b",
            r"[A-Z]x",
            r"\x4F",
            r"\x{4F}",
            r"^\p{Lu}+",
            r"[[:upper:]]",
            r"(?<=\.)\p{Lu}",
        ] {
            assert!(has_uppercase_literal(pattern, false), "{pattern}");
        }
        assert!(has_uppercase_literal(r"foo\Name", true));
    }
    // 검색 도구와 같은 엔진 선택 (flags: w=wordMatch, F=literal, U=multiline, i=ignoreCase)
    fn compile(pattern: &str, flags: &str) -> SearchMatcher {
        let literal = flags.contains('F');
        let opts = PatternOpts {
            ignore_case: flags.contains('i') || !has_uppercase_literal(pattern, literal),
            literal,
            multiline: flags.contains('U'),
            word_match: flags.contains('w'),
        };
        match build_matcher(pattern, &opts, false) {
            Ok(matcher) => SearchMatcher::Linear(matcher),
            Err(_) => SearchMatcher::Fancy(build_fancy_matcher(pattern, &opts).unwrap()),
        }
    }
    fn matched_lines(
        searcher: &mut grep_searcher::Searcher,
        matcher: &SearchMatcher,
        text: &[u8],
    ) -> Vec<u64> {
        struct Numbers(Vec<u64>);
        impl grep_searcher::Sink for Numbers {
            type Error = std::io::Error;
            fn matched(
                &mut self,
                _searcher: &grep_searcher::Searcher,
                found: &grep_searcher::SinkMatch<'_>,
            ) -> Result<bool, std::io::Error> {
                self.0
                    .extend((found.line_number().unwrap()..).take(found.lines().count()));
                Ok(true)
            }
        }
        let mut numbers = Numbers(Vec::new());
        searcher.search_reader(matcher, text, &mut numbers).unwrap();
        numbers.0
    }
    fn lines_of(pattern: &str, flags: &str, text: &[u8]) -> Vec<u64> {
        let mut searcher = grep_searcher::SearcherBuilder::new()
            .multi_line(flags.contains('U'))
            .build();
        matched_lines(&mut searcher, &compile(pattern, flags), text)
    }
    fn given_up(matcher: &SearchMatcher) -> (usize, usize) {
        let SearchMatcher::Fancy(adapter) = matcher else {
            panic!("linear matcher");
        };
        (
            adapter.given_up.lines.load(Ordering::Relaxed),
            adapter.given_up.files.load(Ordering::Relaxed),
        )
    }

    // 기대 줄 번호: rg 15.2.0 --crlf -S (lookaround는 -P) 실측
    #[test]
    fn matched_lines_equal_rg() {
        let text = "@Autowired\n--flag on\na--flag\n$scope = 1\nmy$scope\nfoo-bar foobar\nfoo_bar\n\
            (foo) [bar]\nHELLO World\nhello world\nÉcole école\n가나 이후\n가나다 이후\n(가나)\n\
            한글needle\nneedle, 한글\n\n\x20 indent\nx+y=z\nFoo::bar()\nfoo\r\nfoo bar\r\n\r\n\
            aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaab\nend\n";
        let (legacy, _, _) = encoding_rs::EUC_KR.encode(
            "한글 needle foo\nfoo 가나 bar\nneedle\n한글needle\nfoobar 끝\n가나 Foo\r\nplain foo bar\n",
        );
        let (u, k) = (text.as_bytes(), legacy.as_ref());
        let cases: &[(&str, &[u8], &str, &[u64])] = &[
            ("w", u, r"@Autowired", &[1]),
            ("w", u, r"--flag", &[2]),
            ("w", u, r"\$scope", &[4]),
            ("wF", u, r"$scope", &[4]),
            ("wF", u, r"(foo)", &[8]),
            ("wF", u, r"[bar]", &[8]),
            ("wF", u, r"+", &[]),
            ("wF", u, r"Foo::bar()", &[20]),
            ("w", u, r"foo", &[6, 8, 20, 21, 22]),
            ("w", u, r"foo|bar", &[6, 8, 20, 21, 22]),
            ("w", u, r"가나", &[12, 14]),
            ("w", u, r"이후", &[12, 13]),
            ("w", u, r"한글", &[16]),
            ("w", u, r"needle", &[16]),
            ("w", u, r"école", &[11]),
            ("wi", u, r"hello", &[9, 10]),
            ("w", u, r"=", &[4]),
            ("w", u, r"foo\b", &[6, 8, 20, 21, 22]),
            ("wU", u, r"foo\n", &[]),
            ("w", u, r"\w+-", &[3]),
            ("w", u, r"\p{Lu}\w+", &[1, 9, 11, 20]),
            ("w", k, r"needle", &[1, 3]),
            ("w", k, r"foo", &[1, 2, 6, 7]),
            ("w", k, r"foo.", &[]),
            ("", u, r"\p{Lu}", &[1, 9, 11, 20]),
            ("", u, r"^\p{Lu}+", &[9, 11, 20]),
            ("", u, r"\p{Lu}\w+ \w", &[2, 6, 9, 10, 11, 22]),
            (
                "",
                u,
                r"\P{Lu}\b",
                &[
                    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 19, 20, 21, 22, 24,
                    25,
                ],
            ),
            ("", u, r"[[:upper:]]", &[1, 9, 20]),
            ("", u, r"[A-Z]oo", &[20]),
            ("", u, r"\x48ELLO", &[9]),
            ("", u, r"(?P<Name>hello)", &[9, 10]),
            ("", u, r"\p{Hangul}+$", &[12, 13, 16]),
            ("", k, r"\p{Lu}", &[6]),
            ("", k, r"foo.*bar", &[5, 7]),
            ("U", u, r"foo\nfoo", &[]),
            ("", u, r"foo(?=bar)", &[6]),
            ("", u, r"(?<=\$)scope", &[4, 5]),
            ("", u, r"(?<!\w)foo(?!\w)", &[6, 8, 20, 21, 22]),
            ("", u, r"(\w)\1", &[6, 7, 8, 9, 10, 15, 16, 20, 21, 22, 24]),
            ("", u, r"\p{Lu}(?=o)", &[9, 20]),
            ("", u, r"foo(?= bar$)", &[22]),
            ("w", u, r"-+(?=flag)", &[]),
            ("w", u, r"@(?=A)\w+", &[1]),
            ("w", u, r"(?<=\()foo", &[8]),
            ("w", u, r"가나(?!다)", &[12, 14]),
            ("", u, r"(?<=가)나", &[12, 13, 14]),
            ("", k, r"foo(?=bar)", &[5]),
            ("", k, r"needle(?=$)", &[3, 4]),
            ("U", k, r"foo(?=bar)", &[5]),
            ("U", u, r"foo\n(?=foo)|(?<=foo\n)foo", &[]),
            ("iw", u, r"É(?=c)\w+", &[11]),
            ("w", k, r"foo(?!b)", &[1, 2, 6, 7]),
        ];
        for (flags, text, pattern, lines) in cases {
            assert_eq!(lines_of(pattern, flags, text), *lines, "{flags} {pattern}");
        }

        // rg와 다른 결과: CR은 줄 종결 일부, 비UTF-8 바이트는 알 수 없는 한 글자
        let own: &[(&str, &[u8], &str, &[u64])] = &[
            ("w", u, r"o*", &[1, 2, 3, 4, 8, 14, 16, 17, 18, 20, 23]),
            ("", k, r"(?<=\W)needle", &[1, 4]),
            ("", k, r"^(?!.*needle).*$", &[2, 5, 6, 7]),
            ("", k, r"(?<!x)foo.*bar", &[2, 5, 7]),
            ("U", k, r"needle\n(?=\W)", &[3]),
        ];
        for (flags, text, pattern, lines) in own {
            assert_eq!(lines_of(pattern, flags, text), *lines, "{flags} {pattern}");
        }
    }
    // 기대 줄 번호: rg 15.2.0 --no-config -S 실측 (lookaround는 -P)
    #[test]
    fn patterns_that_name_a_carriage_return_equal_rg() {
        let lf = b"a\n\n  \nb \nfoo\nfoo bar\nab\rcd\n";
        let crlf = b"a\r\n\r\n  \r\nb \r\nfoo\r\nfoo bar\r\nab\rcd\r\n";
        let mixed = b"a\nfoo\r\n\r\n\nb \r\nfoo\n  \n  \r\n";
        let texts: [&[u8]; 3] = [lf, crlf, mixed];
        let equal: &[(&str, [&[u64]; 3])] = &[
            (r"^\s*\r?$", [&[2, 3], &[2, 3], &[3, 4, 7, 8]]),
            (r"^\r?$", [&[2], &[2], &[3, 4]]),
            (r"^\r*$", [&[2], &[2], &[3, 4]]),
            (r"^\r$", [&[], &[2], &[3]]),
            (r"^a?\r?$", [&[1, 2], &[1, 2], &[1, 3, 4]]),
            (r"foo\r", [&[], &[5], &[2]]),
            (r"foo\r?$", [&[5], &[5], &[2, 6]]),
            (r"foo(\r|$)", [&[5], &[5], &[2, 6]]),
            (r"foo[ \t\r]*$", [&[5], &[5], &[2, 6]]),
            (r"foo[\r\n]*$", [&[5], &[5], &[2, 6]]),
            (r"\r$", [&[], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"\x0D$", [&[], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"\r", [&[7], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"[\r]", [&[7], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"\r.", [&[7], &[7], &[]]),
            (r"\s+\r$", [&[], &[3, 4], &[5, 8]]),
            (r"^[^\r]*\r$", [&[], &[1, 2, 3, 4, 5, 6], &[2, 3, 5, 8]]),
            (r"\w\r?$", [&[1, 5, 6, 7], &[1, 5, 6, 7], &[1, 2, 6]]),
            (r"(?!a)^\r?$", [&[2], &[2], &[3, 4]]),
            (r"^(?!foo)\s*\r?$", [&[2, 3], &[2, 3], &[3, 4, 7, 8]]),
            (
                r"^(?!\r?$)",
                [
                    &[1, 3, 4, 5, 6, 7],
                    &[1, 3, 4, 5, 6, 7],
                    &[1, 2, 5, 6, 7, 8],
                ],
            ),
            (r"foo(?!\r)", [&[5, 6], &[6], &[6]]),
            (r"foo(?=\r)", [&[], &[5], &[2]]),
            (r"(?<=\r)$", [&[], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"^(?!.*\r$)", [&[1, 2, 3, 4, 5, 6, 7], &[], &[1, 4, 6, 7]]),
            (
                r"\s\r?$",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (
                r"\W\r?$",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (r"foo\s\r?$", [&[], &[5], &[2]]),
            (r"foo.\r?$", [&[], &[5], &[2]]),
            (
                r"(?<=\s)\r?$",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (r"foo$|bar\r", [&[5], &[6], &[6]]),
            (r"^(foo|\r)$", [&[5], &[2], &[3, 6]]),
            (
                r"\s$|foo\r",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (r"[^\r\n]+$", [&[1, 3, 4, 5, 6, 7], &[], &[1, 6, 7]]),
            (
                r";?[\s\r\n]+$",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (r"^[\s\r\n]+$", [&[3], &[2, 3], &[3, 7, 8]]),
            (r"^[\s\r\n]*$", [&[2, 3], &[2, 3], &[3, 4, 7, 8]]),
            (r"foo(\r|\s)", [&[6], &[5, 6], &[2]]),
            (r"foo[\s\r\n]+", [&[6], &[5, 6], &[2]]),
            (r"foo\s*\r", [&[], &[5], &[2]]),
            (r".\r$", [&[], &[1, 3, 4, 5, 6, 7], &[2, 5, 8]]),
            (r"foo[^\r\n]*$", [&[5, 6], &[], &[6]]),
            (r"[^\r]$", [&[1, 3, 4, 5, 6, 7], &[], &[1, 6, 7]]),
            (r"o\x{d}", [&[], &[5], &[2]]),
            (r"o\u000d$", [&[], &[5], &[2]]),
            (r"[\n-\r]$", [&[], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 8]]),
            (r"(?R)foo$\r", [&[], &[5], &[2]]),
            (r"(?=f)foo\x0D$", [&[], &[5], &[2]]),
            (r"(?=f)foo\x{d}$", [&[], &[5], &[2]]),
            (r"(?=f)foo\u000d$", [&[], &[5], &[2]]),
            (
                r"(?!x)[\s\r\n]+$",
                [&[3, 4], &[1, 2, 3, 4, 5, 6, 7], &[2, 3, 5, 7, 8]],
            ),
            (r"(o)\1(\r|\s)", [&[6], &[5, 6], &[2]]),
        ];
        for (pattern, expected) in equal {
            let found = texts.map(|text| lines_of(pattern, "", text));
            assert_eq!(found, *expected, "{pattern}");
        }

        // 단어 단위와 리터럴
        for (flags, pattern, lines) in [
            ("w", r"foo\r?", vec![5, 6]),
            ("w", r"foo\r", vec![5]),
            ("w", r"(?=f)foo\r?$", vec![5]),
            ("F", "foo\r", vec![5]),
        ] {
            assert_eq!(lines_of(pattern, flags, crlf), lines, "{flags} {pattern}");
        }

        // multiline은 CR을 그대로 둔다
        assert_eq!(lines_of(r"foo\r\n\r\n", "U", mixed), [2, 3]);
    }
    #[test]
    fn empty_word_match_keeps_the_slow_line_path() {
        for (pattern, line_bound) in [("foo", true), ("o*", false), (r"[a-z]+", false)] {
            let SearchMatcher::Linear(adapter) = compile(pattern, "w") else {
                panic!("{pattern}: fancy matcher");
            };
            assert_eq!(adapter.line_bound, line_bound, "{pattern}");
        }
        assert_eq!(lines_of("o*", "w", b"foo\r\n oo\r\n"), [2]);
    }
    #[test]
    fn look_around_counts_what_it_gives_up_on() {
        // 줄 1은 한도 초과, 줄 2는 정상
        let text = format!("{}b\nab\n", "a".repeat(40));
        for (flags, lines, counts) in [("", vec![2], (1, 0)), ("U", vec![], (0, 1))] {
            let matcher = compile(r"(?:(?=a)a+)+c|b$", flags);
            let mut searcher = grep_searcher::SearcherBuilder::new()
                .multi_line(flags.contains('U'))
                .build();
            let shared = matcher.clone();
            assert_eq!(
                matched_lines(&mut searcher, &shared, text.as_bytes()),
                lines,
                "{flags}"
            );
            assert_eq!(given_up(&matcher), counts, "{flags}");
        }
    }
    #[test]
    fn look_around_searches_text_longer_than_the_backtrack_limit() {
        let filler = "x".repeat(FANCY_BACKTRACK_LIMIT + 100);
        let text = format!("{filler}ab\n");
        for flags in ["", "U"] {
            let matcher = compile("(?<=a)b(?!c)", flags);
            let mut searcher = grep_searcher::SearcherBuilder::new()
                .multi_line(flags.contains('U'))
                .build();
            assert_eq!(
                matched_lines(&mut searcher, &matcher, text.as_bytes()),
                [1],
                "{flags}"
            );
            assert_eq!(given_up(&matcher), (0, 0), "{flags}");
        }
    }
    #[test]
    fn multiline_look_around_validates_each_file_once() {
        let matcher = compile("foo(?=bar)|(?<=foobar\n)baz", "U");
        let SearchMatcher::Fancy(adapter) = &matcher else {
            panic!("linear matcher");
        };
        let text = "가 foobar\n".repeat(500);
        let copy = || {
            let searched = adapter.searched.lock().unwrap();
            searched.as_ref().map(|file| file.text.as_ptr().addr())
        };
        let mut pos = 0;
        let mut copies = Vec::new();
        while let Some(found) = matcher.find(&text.as_bytes()[pos..]).unwrap() {
            pos += found.end();
            copies.push(copy());
            // 긴 줄 절단용 조각 검색
            assert!(matcher.find(b"foobar").unwrap().is_some());
        }
        assert_eq!(copies.len(), 500);
        assert!(copies[0].is_some());
        assert!(copies.iter().all(|seen| *seen == copies[0]));

        // 재개 지점의 lookbehind, 같은 버퍼·같은 길이의 다음 파일
        let mut searcher = grep_searcher::SearcherBuilder::new()
            .multi_line(true)
            .build();
        for (text, lines) in [
            ("foobar\nbaz\nfoobar\n", vec![1, 2, 3]),
            ("foobar\nfoobar\nbaz\n", vec![1, 2, 3]),
            ("nothing here\nfoobar\n", vec![2]),
        ] {
            let found = matched_lines(&mut searcher, &matcher, text.as_bytes());
            assert_eq!(found, lines, "{text}");
        }
    }
    #[test]
    fn empty_look_around_match_resumes_on_a_character() {
        assert_eq!(lines_of("x*(?!y)", "U", "한글\n가나\n".as_bytes()), [1, 2]);
    }
    #[test]
    fn fancy_engine_limits_are_errors_not_literal_fallback() {
        let dir =
            std::env::temp_dir().join(format!("rust-fs-mcp-fancy-limits-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "abc\n").unwrap();
        let nested = format!("{}a{}", "(?=".repeat(70), ")".repeat(70));
        for (pattern, reason) in [
            (r"(?-u:\xFF)(?=a)".to_string(), "Unicode mode"),
            (nested, "too deeply nested"),
        ] {
            let response = crate::tools::dispatch_tool_call(
                "search-file-contents",
                Some(serde_json::json!({ "items": [{
                    "path": dir.display().to_string(),
                    "pattern": pattern
                }] })),
            );
            let text = response.to_string();
            assert!(
                text.contains("Invalid search pattern (backtracking engine)"),
                "{pattern}: {text}"
            );
            assert!(text.contains(reason), "{pattern}: {text}");
            assert!(!text.contains("literal fallback"), "{pattern}: {text}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

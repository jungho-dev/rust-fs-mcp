//! html.rs
//! core::web::html
//!
//! Text, markdown, links, and readability converters over the dom tree.
//! No build script and no third-party parser crate (closed-network antivirus constraint).
//!

use std::collections::HashSet;

use super::dom::{Document, SKIP_TAGS, parse_document};

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "body",
    "center",
    "dd",
    "details",
    "dialog",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "header",
    "hgroup",
    "html",
    "legend",
    "li",
    "main",
    "nav",
    "search",
    "section",
    "summary",
    "tr",
];
const PRUNE_TAGS: &[&str] = &[
    "nav", "header", "footer", "aside", "form", "button", "dialog", "menu", "menuitem",
];
const PRUNE_ROLES: &[&str] = &[
    "alertdialog",
    "complementary",
    "contentinfo",
    "dialog",
    "navigation",
];
// class·id 토큰 비교 (4자 이상은 접두 일치)
const UNLIKELY_HINTS: &[&str] = &[
    "ad",
    "ads",
    "advert",
    "banner",
    "breadcrumb",
    "comment",
    "cookie",
    "footer",
    "gdpr",
    "masthead",
    "menu",
    "modal",
    "nav",
    "navbar",
    "navigation",
    "popup",
    "promo",
    "related",
    "share",
    "sidebar",
    "social",
    "sponsor",
    "subscribe",
    "toolbar",
    "widget",
];
const LIKELY_HINTS: &[&str] = &[
    "article", "body", "content", "entry", "main", "post", "story", "text",
];
const CONTAINER_TAGS: &[&str] = &["article", "body", "div", "form", "html", "main", "section"];
// 이보다 짧은 본문은 추출 실패로 봄
const MIN_READABLE_CHARS: usize = 200;
const MAX_BASE_HREF_LEN: usize = 2048;

// 0. 링크 기준 주소 -----------------------------------------------------------
#[derive(Default)]
struct LinkBase {
    url: Option<String>,
    // 절대 주소 총량 상한 (출력 크기를 입력에 비례)
    budget: usize,
}
impl LinkBase {
    fn new(doc: &Document, page: Option<&str>) -> Self {
        // <base href> 반영
        let base_href = (0..doc.node_count())
            .filter(|&id| doc.tag(id) == "base")
            .find_map(|id| doc.attr(id, "href"))
            .filter(|href| !href.is_empty() && href.len() <= MAX_BASE_HREF_LEN);
        let url = match (base_href, page) {
            (Some(href), Some(page)) => Some(crate::core::web::resolve_url(page, &href)),
            (Some(href), None) => Some(href).filter(|href| href.contains("://")),
            (None, page) => page.map(str::to_string),
        };
        Self {
            url,
            budget: doc.source_len() * 16 + 65_536,
        }
    }
    fn resolve(&mut self, href: String) -> String {
        let resolved = match &self.url {
            Some(url) if self.budget > 0 => crate::core::web::resolve_url(url, &href),
            _ => href,
        };
        self.budget = self.budget.saturating_sub(resolved.len());
        resolved
    }
}

// 1. 블록 출력기 --------------------------------------------------------------
struct BlockWriter<'a> {
    doc: &'a Document<'a>,
    skipped: Option<&'a [bool]>,
    markdown: bool,
    links: LinkBase,
    out: String,
    prefix: String,
    // 줄 접두어 총량 상한 (출력 크기를 입력에 비례)
    prefix_budget: usize,
    pending_breaks: usize,
    pending_space: bool,
    // 첫 내용 앞 (바깥 접두어 길이, 글머리표)
    pending_marker: Option<(usize, String)>,
    pending_heading: usize,
    // 내용이 나올 때까지 미룬 여는 표시
    openers: String,
    pre_depth: usize,
    // 표 한 줄 안의 셀 시작 (줄바꿈은 공백)
    cell_start: Option<usize>,
    list_stack: Vec<Option<i64>>,
}
impl<'a> BlockWriter<'a> {
    fn new(doc: &'a Document<'a>, skipped: Option<&'a [bool]>, markdown: bool) -> Self {
        Self {
            doc,
            skipped,
            markdown,
            links: LinkBase::default(),
            out: String::new(),
            prefix: String::new(),
            prefix_budget: doc.source_len() * 2 + 4096,
            pending_breaks: 0,
            pending_space: false,
            pending_marker: None,
            pending_heading: 0,
            openers: String::new(),
            pre_depth: 0,
            cell_start: None,
            list_stack: Vec::new(),
        }
    }
    // 대기 중인 줄바꿈·공백·표시를 반영한 뒤 조각 기록
    fn emit_piece(&mut self, piece: &str) {
        if piece.is_empty() {
            return;
        }
        let marker = self.pending_marker.take();
        let starts_line = self.out.is_empty() || self.pending_breaks > 0 || marker.is_some();

        // 1. 셀 안 구분 공백
        if let Some(cell_start) = self.cell_start {
            let has_gap = starts_line || self.pending_space;
            if has_gap && self.out.len() > cell_start && !self.out.ends_with(' ') {
                self.out.push(' ');
            }
            self.out
                .push_str(marker.as_ref().map_or("", |(_, text)| text));
        }
        // 2. 새 줄
        else if starts_line {
            if !self.out.is_empty() {
                let is_padding = |ch: char| ch.is_whitespace() && ch != '\n';
                let kept = self.out.trim_end_matches(is_padding).len();
                self.out.truncate(kept);
                let breaks = self.pending_breaks.max(1);
                self.out.extend(std::iter::repeat_n('\n', breaks));
            }
            let (prefix_len, marker) = marker.unwrap_or((self.prefix.len(), String::new()));
            if prefix_len <= self.prefix_budget {
                self.prefix_budget -= prefix_len;
                self.out.push_str(&self.prefix[..prefix_len]);
            }
            self.out.push_str(&marker);
        }
        // 3. 같은 줄 공백
        else if self.pending_space && !self.out.ends_with([' ', '\n']) {
            self.out.push(' ');
        }

        // 4. 미룬 표시·조각
        if self.pending_heading > 0 {
            let marks = std::iter::repeat_n('#', self.pending_heading);
            self.out.extend(marks);
            self.out.push(' ');
        }
        self.out.push_str(&self.openers);
        self.out.push_str(piece);
        self.openers.clear();
        self.pending_heading = 0;
        self.pending_breaks = 0;
        self.pending_space = false;
    }
    // 공백 축약 텍스트, pre 안에서는 원문 유지
    fn emit_text(&mut self, text: &str) {
        if self.pre_depth > 0 {
            for (index, line) in text.split('\n').enumerate() {
                if index > 0 {
                    self.pending_breaks += 1;
                }
                self.emit_piece(line.trim_end_matches('\r'));
            }
            return;
        }
        let mut word_start: Option<usize> = None;
        for (index, ch) in text.char_indices() {
            let is_space = ch.is_whitespace() && ch != '\u{a0}';
            match (is_space, word_start) {
                (true, Some(start)) => {
                    self.emit_piece(&text[start..index]);
                    self.pending_space = true;
                    word_start = None;
                }
                (true, None) => self.pending_space = true,
                (false, None) => word_start = Some(index),
                (false, Some(_)) => {}
            }
        }
        if let Some(start) = word_start {
            self.emit_piece(&text[start..]);
        }
    }
    fn write_children(&mut self, id: usize) {
        let doc = self.doc;
        for child in doc.children(id) {
            self.write_node(child);
        }
    }
    fn write_node(&mut self, id: usize) {
        let doc = self.doc;
        if self.skipped.is_some_and(|skipped| skipped[id]) {
            return;
        }
        if let Some(text) = doc.text(id) {
            self.emit_text(&text);
            return;
        }
        let name = doc.tag(id);
        if SKIP_TAGS.contains(&name) {
            return;
        }
        match name {
            // 1. 제목
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.pending_breaks = self.pending_breaks.max(2);
                if self.markdown {
                    self.pending_heading = usize::from(name.as_bytes()[1] - b'0');
                }
                self.write_children(id);
                self.pending_heading = 0;
                self.pending_breaks = self.pending_breaks.max(2);
            }

            // 2. 문단·구획
            "p" | "caption" => {
                self.pending_breaks = self.pending_breaks.max(2);
                self.write_children(id);
                self.pending_breaks = self.pending_breaks.max(2);
            }
            "br" if self.pre_depth > 0 => self.pending_breaks += 1,
            "br" => self.pending_breaks = (self.pending_breaks + 1).min(2),
            "hr" => {
                self.pending_breaks = self.pending_breaks.max(2);
                self.emit_piece("---");
                self.pending_breaks = self.pending_breaks.max(2);
            }
            "blockquote" => {
                self.pending_breaks = self.pending_breaks.max(2);
                let outer_len = self.prefix.len();
                self.prefix.push_str("> ");
                self.write_children(id);
                self.prefix.truncate(outer_len);
                self.pending_breaks = self.pending_breaks.max(2);
            }

            // 3. 코드 블록
            "pre" => {
                self.pending_breaks = self.pending_breaks.max(2);
                let is_fenced = self.markdown
                    && self.pre_depth == 0
                    && self.cell_start.is_none()
                    && doc.text_len(id) > 0;
                if is_fenced {
                    self.emit_piece("```");
                    self.pending_breaks = 1;
                }
                self.pre_depth += 1;
                for child in doc.children(id) {
                    match doc.text(child) {
                        Some(text) if child == id + 1 => {
                            let body = text.strip_prefix('\r').unwrap_or(&text);
                            self.emit_text(body.strip_prefix('\n').unwrap_or(body));
                        }
                        _ => self.write_node(child),
                    }
                }
                self.pre_depth -= 1;
                if is_fenced {
                    self.pending_breaks = 1;
                    self.emit_piece("```");
                }
                self.pending_breaks = self.pending_breaks.max(2);
            }

            // 4. 목록
            "ul" | "ol" | "menu" => {
                let breaks = if self.list_stack.is_empty() { 2 } else { 1 };
                self.pending_breaks = self.pending_breaks.max(breaks);
                let start = doc.attr(id, "start").and_then(|raw| raw.parse().ok());
                self.list_stack
                    .push((name == "ol").then_some(start.unwrap_or(1)));
                self.write_children(id);
                self.list_stack.pop();
                self.pending_breaks = self.pending_breaks.max(breaks);
            }
            "li" => {
                self.pending_breaks = self.pending_breaks.max(1);
                let marker = match self.list_stack.last_mut() {
                    Some(Some(number)) => {
                        let marker = format!("{number}. ");
                        *number = number.saturating_add(1);
                        marker
                    }
                    _ => "* ".to_string(),
                };
                let outer_len = self.prefix.len();
                self.prefix.push_str(&" ".repeat(marker.len()));
                self.pending_marker = Some((outer_len, marker));
                self.write_children(id);
                self.pending_marker = None;
                self.prefix.truncate(outer_len);
                self.pending_breaks = self.pending_breaks.max(1);
            }

            // 5. 표
            "table" => {
                self.pending_breaks = self.pending_breaks.max(2);
                let mut needs_header = self.markdown;
                let mut cursor = id + 1;
                while cursor < doc.end(id) {
                    let row_limit = match doc.tag(cursor) {
                        "tr" => doc.end(cursor),
                        "td" | "th" => doc.end(doc.parent(cursor)),
                        _ if doc.holds_cells(cursor)
                            && !self.skipped.is_some_and(|skipped| skipped[cursor]) =>
                        {
                            cursor += 1;
                            continue;
                        }
                        _ => {
                            self.write_node(cursor);
                            cursor = doc.end(cursor);
                            continue;
                        }
                    };
                    if self.skipped.is_some_and(|skipped| skipped[cursor]) {
                        cursor = doc.end(cursor);
                        continue;
                    }
                    let row_start = cursor + usize::from(doc.tag(cursor) == "tr");
                    cursor = self.write_row(row_start, row_limit, &mut needs_header);
                }
                self.pending_breaks = self.pending_breaks.max(2);
            }
            "td" | "th" => {
                self.pending_space = true;
                self.write_children(id);
                self.pending_space = true;
            }

            // 6. 인라인 강조·코드
            "strong" | "b" | "em" | "i" | "del" | "s" | "code" | "kbd" | "samp"
                if self.markdown && self.pre_depth == 0 =>
            {
                let mark = match name {
                    "strong" | "b" => "**",
                    "em" | "i" => "*",
                    "del" | "s" => "~~",
                    _ => "`",
                };
                let held = self.openers.len();
                self.openers.push_str(mark);
                self.write_children(id);
                if self.openers.len() > held {
                    self.openers.truncate(held);
                } else {
                    self.out.push_str(mark);
                }
            }

            // 7. 링크·이미지
            "a" if self.markdown && self.pre_depth == 0 => {
                let href = doc.attr(id, "href").unwrap_or_default();
                let linkable = !href.is_empty()
                    && !href.starts_with('#')
                    && !href.to_ascii_lowercase().starts_with("javascript:");
                if !linkable {
                    self.write_children(id);
                    return;
                }
                let target = self.links.resolve(href.replace(['\n', '\r', '\t'], ""));
                let held = self.openers.len();
                self.openers.push('[');
                self.write_children(id);
                if self.openers.len() > held {
                    self.openers.truncate(held);
                    self.emit_piece(&format!("[]({target})"));
                } else {
                    self.out.push_str(&format!("]({target})"));
                }
            }
            "img" => {
                let alt = doc.attr(id, "alt").unwrap_or_default();
                let alt = alt.split_whitespace().collect::<Vec<_>>().join(" ");
                let src = doc.attr(id, "src").unwrap_or_default();
                if self.markdown && self.pre_depth == 0 && !src.is_empty() {
                    let target = self.links.resolve(src.replace(['\n', '\r', '\t'], ""));
                    self.emit_piece(&format!("![{alt}]({target})"));
                } else {
                    self.emit_piece(&alt);
                }
            }

            // 8. 기타 블록·인라인
            _ if BLOCK_TAGS.contains(&name) => {
                self.pending_breaks = self.pending_breaks.max(1);
                self.write_children(id);
                self.pending_breaks = self.pending_breaks.max(1);
            }
            _ => self.write_children(id),
        }
    }
    // 표의 한 줄, 다음 줄 자리 반환
    fn write_row(&mut self, start: usize, limit: usize, needs_header: &mut bool) -> usize {
        let doc = self.doc;

        // 1. 셀 수집 (셀 밖 내용 포함)
        let mut cells: Vec<usize> = Vec::new();
        let mut cursor = start;
        while cursor < limit {
            match doc.tag(cursor) {
                "caption" | "tbody" | "tfoot" | "thead" | "tr" => break,
                "td" | "th" => cells.push(cursor),
                _ if doc.holds_cells(cursor) => {
                    cursor += 1;
                    continue;
                }
                _ if doc.text_len(cursor) > 0 => cells.push(cursor),
                _ => {}
            }
            cursor = doc.end(cursor);
        }
        if let Some(skipped) = self.skipped {
            cells.retain(|&cell| !skipped[cell]);
        }

        // 2. 배치용 표 (블록을 담은 셀)
        if cells.iter().any(|&cell| doc.holds_blocks(cell)) {
            for &cell in &cells {
                self.pending_breaks = self.pending_breaks.max(1);
                match doc.tag(cell) {
                    "td" | "th" => self.write_children(cell),
                    _ => self.write_node(cell),
                }
                self.pending_breaks = self.pending_breaks.max(1);
            }
            *needs_header = false;
            return cursor;
        }

        // 3. 한 줄 셀
        let mut row = BlockWriter::new(doc, self.skipped, self.markdown);
        row.pre_depth = self.pre_depth;
        row.links = std::mem::take(&mut self.links);
        let mut has_text = false;
        for (index, &cell) in cells.iter().enumerate() {
            if index > 0 {
                row.out.push_str(" | ");
            }
            let cell_start = row.out.len();
            row.cell_start = Some(cell_start);
            row.pending_breaks = 0;
            row.pending_space = false;
            match doc.tag(cell) {
                "td" | "th" => row.write_children(cell),
                _ => row.write_node(cell),
            }
            let cell_text = row.out[cell_start..].trim_end();
            has_text |= !cell_text.is_empty();
            let cell_text = if self.markdown && cell_text.contains('|') {
                cell_text.replace('|', "\\|")
            } else {
                cell_text.to_string()
            };
            row.out.truncate(cell_start);
            row.out.push_str(&cell_text);
        }
        self.links = row.links;
        if !has_text {
            return cursor;
        }

        // 4. 줄 기록
        self.pending_breaks = self.pending_breaks.max(1);
        if self.markdown {
            self.emit_piece(&format!("| {} |", row.out));
        } else {
            self.emit_piece(&row.out);
        }
        self.pending_breaks = 1;
        if std::mem::take(needs_header) {
            self.emit_piece(&format!("|{}", " --- |".repeat(cells.len())));
            self.pending_breaks = 1;
        }
        cursor
    }
    fn finish_output(mut self) -> String {
        let kept = self.out.trim_end().len();
        self.out.truncate(kept);
        if self.out.starts_with('\n') {
            return self.out.trim_start_matches('\n').to_string();
        }
        self.out
    }
}

// 2. 공개 변환 ----------------------------------------------------------------
pub fn html_to_text(html: &str) -> String {
    let doc = parse_document(html);
    let mut writer = BlockWriter::new(&doc, None, false);
    writer.write_children(0);
    writer.finish_output()
}
pub fn html_to_markdown(html: &str) -> String {
    html_to_markdown_at(html, None)
}
// Markdown with link and image addresses made absolute against the page address.
pub fn html_to_markdown_at(html: &str, page: Option<&str>) -> String {
    let doc = parse_document(html);
    let mut writer = BlockWriter::new(&doc, None, true);
    writer.links = LinkBase::new(&doc, page);
    writer.write_children(0);
    writer.finish_output()
}
pub fn html_links(html: &str, base: Option<&str>) -> Vec<String> {
    let doc = parse_document(html);
    let mut base = LinkBase::new(&doc, base);
    let mut seen = HashSet::new();
    let mut links = Vec::new();
    for id in 0..doc.node_count() {
        if doc.tag(id) != "a" {
            continue;
        }
        let Some(href) = doc.attr(id, "href") else {
            continue;
        };
        let href = href.replace(['\n', '\r', '\t'], "");
        let inert = ["javascript:", "mailto:", "tel:"].iter().any(|scheme| {
            href.as_bytes()
                .get(..scheme.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(scheme.as_bytes()))
        });
        if href.is_empty() || href.starts_with('#') || inert {
            continue;
        }
        let resolved = base.resolve(href);
        if seen.insert(resolved.clone()) {
            links.push(resolved);
        }
    }
    links
}

// 3. 본문 추출 ----------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct ReadableDoc {
    pub title: String,
    pub text: String,
    pub length: usize,
}
pub fn html_readability(html: &str) -> ReadableDoc {
    let doc = parse_document(html);
    let render_children = |id: usize| {
        let mut writer = BlockWriter::new(&doc, None, false);
        writer.write_children(id);
        writer.finish_output().replace('\n', " ")
    };

    // 1. 제목
    let mut title = String::new();
    let mut og_title = String::new();
    let mut first_h1 = None;
    for id in 0..doc.node_count() {
        match doc.tag(id) {
            "title" if title.is_empty() && doc.tag(doc.parent(id)) != "svg" => {
                title = render_children(id);
            }
            "h1" if first_h1.is_none() && doc.text_len(id) > 0 => first_h1 = Some(id),
            "meta" if og_title.is_empty() => {
                let is_og_title = ["name", "property"].iter().any(|key| {
                    doc.attr(id, key)
                        .is_some_and(|name| name.eq_ignore_ascii_case("og:title"))
                });
                if is_og_title {
                    og_title = doc.attr(id, "content").unwrap_or_default();
                }
            }
            _ => {}
        }
    }
    if title.is_empty() {
        title = og_title;
    }
    if let Some(heading) = first_h1.filter(|_| title.is_empty()) {
        title = render_children(heading);
    }

    // 2. 본문 뿌리에서 잡음을 뺀 결과, 짧으면 범위 확대
    let page = PageOutline::new(&doc);
    let root = page.find_content_root();
    let mut text = String::new();
    for scope in [Some(root), Some(0), None] {
        let skipped = scope.map(|scope| page.mark_noise(scope));
        let mut writer = BlockWriter::new(&doc, skipped.as_deref(), false);
        writer.write_node(scope.unwrap_or(0));
        text = writer.finish_output();
        if text.chars().count() >= MIN_READABLE_CHARS {
            break;
        }
    }
    let length = text.chars().count();
    ReadableDoc {
        title,
        text,
        length,
    }
}

// 4. 본문 위치 판정 -----------------------------------------------------------
struct PageOutline<'a> {
    doc: &'a Document<'a>,
    // 링크·버튼 밖 글자 바이트 (하위 합계)
    prose: Vec<usize>,
}
impl<'a> PageOutline<'a> {
    fn new(doc: &'a Document<'a>) -> Self {
        let mut prose = vec![0usize; doc.node_count()];
        let mut id = 0;
        while id < doc.node_count() {
            let tag = doc.tag(id);
            if matches!(tag, "a" | "button") || SKIP_TAGS.contains(&tag) {
                id = doc.end(id);
                continue;
            }
            if tag.is_empty() {
                prose[id] = doc.text_len(id);
            }
            id += 1;
        }
        for id in (1..prose.len()).rev() {
            prose[doc.parent(id)] += prose[id];
        }
        Self { doc, prose }
    }
    // scope 안의 잡음 요소, 글의 대부분을 담은 요소는 제외
    fn mark_noise(&self, scope: usize) -> Vec<bool> {
        let doc = self.doc;
        let mut by_tag = vec![false; doc.node_count()];
        let mut by_hint = by_tag.clone();
        let mut tag_kept = self.prose[scope];
        let mut hint_kept = self.prose[scope];
        let mut hinted_end = 0;
        let mut code_end = 0;
        let mut id = scope + 1;
        while id < doc.end(scope) {
            let tag = doc.tag(id);
            if tag.is_empty() || matches!(tag, "html" | "body") {
                id += 1;
                continue;
            }

            // 1. 숨김·비본문 요소
            let hidden = doc
                .attr(id, "hidden")
                .is_some_and(|state| !state.eq_ignore_ascii_case("until-found"))
                || doc.attr(id, "aria-hidden").as_deref() == Some("true");

            // 2. 구획 요소 (양식·머리글은 1/4, 나머지는 2/3 이상이면 본문)
            let role = doc.attr(id, "role").unwrap_or_default();
            let is_section_noise =
                PRUNE_TAGS.contains(&tag) || PRUNE_ROLES.contains(&role.as_str());
            let holds_most = self.prose[id] * 3 > self.prose[scope] * 2;
            let is_content = match tag {
                "form" | "header" => self.prose[id] * 4 > self.prose[scope],
                "aside" if scope > 0 => self.prose[id] * 2 > doc.text_len(id),
                "button" | "dialog" => false,
                _ => holds_most,
            };
            if hidden || SKIP_TAGS.contains(&tag) || (is_section_noise && !is_content) {
                by_tag[id] = true;
                by_hint[id] = true;
                tag_kept -= self.prose[id];
                if id >= hinted_end {
                    hint_kept -= self.prose[id];
                }
                id = doc.end(id);
                continue;
            }

            // 3. class·id 단서 (코드 강조 class 제외)
            if matches!(tag, "pre" | "code") {
                code_end = code_end.max(doc.end(id));
            }
            if id >= hinted_end && id >= code_end && !holds_most && self.has_noise_name(id) {
                by_hint[id] = true;
                hint_kept -= self.prose[id];
                hinted_end = doc.end(id);
            }
            id += 1;
        }

        // 4. 단서가 글을 거의 지우면 구획 요소만 사용
        if hint_kept * 4 < tag_kept {
            by_tag
        } else {
            by_hint
        }
    }
    fn has_noise_name(&self, id: usize) -> bool {
        let class = self.doc.attr(id, "class").unwrap_or_default();
        let own_id = self.doc.attr(id, "id").unwrap_or_default();
        let names = format!("{class} {own_id}").to_ascii_lowercase();
        // 유틸리티 class 값은 이름이 아님
        let tokens: Vec<&str> = names
            .split_ascii_whitespace()
            .filter(|name| !name.contains([':', '[', '(']))
            .flat_map(|name| name.split(|ch: char| !ch.is_ascii_alphanumeric()))
            .filter(|token| !token.is_empty())
            .collect();
        let hits = |words: &[&str]| {
            tokens.iter().any(|token| {
                words
                    .iter()
                    .any(|word| token == word || (word.len() >= 4 && token.starts_with(word)))
            })
        };
        hits(UNLIKELY_HINTS) && !hits(LIKELY_HINTS)
    }
    fn find_content_root(&self) -> usize {
        let doc = self.doc;

        // 1. 잡음을 뺀 글자 바이트 (하위 합계)
        let skipped = self.mark_noise(0);
        let mut kept = vec![0usize; doc.node_count()];
        let mut kept_prose = kept.clone();
        for id in (1..kept.len()).rev() {
            if skipped[id] {
                (kept[id], kept_prose[id]) = (0, 0);
                continue;
            }
            if doc.tag(id).is_empty() {
                (kept[id], kept_prose[id]) = (doc.text_len(id), self.prose[id]);
            }
            let parent = doc.parent(id);
            kept[parent] += kept[id];
            kept_prose[parent] += kept_prose[id];
        }

        // 2. main·article 중 가장 긴 요소
        let mut main_root = 0;
        let mut article_root = 0;
        let mut noise_end = 0;
        for id in 1..doc.node_count() {
            if skipped[id] {
                noise_end = noise_end.max(doc.end(id));
            }
            let tag = doc.tag(id);
            let is_main = tag == "main" || doc.attr(id, "role").as_deref() == Some("main");
            if is_main && (main_root == 0 || self.prose[id] > self.prose[main_root]) {
                main_root = id;
            }
            let is_article = tag == "article" && id >= noise_end;
            if is_article && (article_root == 0 || kept[id] > kept[article_root]) {
                article_root = id;
            }
        }
        if doc.text_len(main_root) >= MIN_READABLE_CHARS
            && main_root > 0
            && doc.text_len(main_root) * 4 >= kept[0]
        {
            return main_root;
        }
        if article_root > 0
            && kept[article_root] >= MIN_READABLE_CHARS
            && kept[article_root] * 2 >= kept[0]
        {
            return article_root;
        }

        // 3. 글이 밖에 남지 않는 가장 안쪽 상자
        let mut root = 0;
        while let Some(child) = doc.children(root).find(|&child| {
            CONTAINER_TAGS.contains(&doc.tag(child))
                && kept[child] * 5 >= kept[0] * 4
                && kept_prose[child] + MIN_READABLE_CHARS > kept_prose[0]
        }) {
            root = child;
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::web::dom::MAX_TREE_DEPTH;

    // 1-1. 링크 추출 ----------------------------------------------------------
    #[test]
    fn extracts_and_dedupes_links() {
        let html = "<a href=\"/x\">1</a><a href=\"/x\">dup</a><a href=\"#f\">frag</a><a href=\"https://e.com/y\">2</a>";
        let links = html_links(html, Some("https://ex.com/base"));
        assert_eq!(links, vec!["https://ex.com/x", "https://e.com/y"]);
    }
    // 1-2. 링크 추출 ----------------------------------------------------------
    #[test]
    fn filters_inert_schemes_ignoring_case() {
        let html = "<a href=\"JavaScript:void(0)\">j</a><a href=\"MAILTO:x@example.com\">m</a><a href=\" Tel:+1\">t</a><a href=\"?page=2\">q</a><a href=\"HTTPS://E.com/y\">abs</a><a href=\"data:text/plain,hi\">d</a>";
        let links = html_links(html, Some("https://ex.com/a/list"));
        assert_eq!(
            links,
            vec![
                "https://ex.com/a/list?page=2",
                "HTTPS://E.com/y",
                "data:text/plain,hi"
            ]
        );
    }
    // 2-1. 텍스트·마크다운 변환 -----------------------------------------------
    #[test]
    fn converts_markdown_and_text() {
        let html = "<h1>Title</h1><p>Body</p>";
        assert_eq!(html_to_markdown(html), "# Title\n\nBody");
        assert_eq!(html_to_text(html), "Title\n\nBody");
    }
    // 2-2. 텍스트·마크다운 변환 -----------------------------------------------
    #[test]
    fn skips_scripts_and_decodes_entities() {
        let html = "<html><head><title>T</title><style>p{}</style></head><body><script>if (a < b) {}</script><p>A &amp; B &lt;3 &#x41;&#66; &unknown; R&D</p></body></html>";
        assert_eq!(html_to_text(html), "A & B <3 AB &unknown; R&D");
    }
    // 2-3. 텍스트·마크다운 변환 -----------------------------------------------
    #[test]
    fn renders_lists_inline_and_code() {
        let html = "<p>see <a href=\"/doc\">the <b>docs</b></a></p><ul><li>one<li>two<ol><li>nested</ol></ul><pre>\nfn main() {\n    x\n}</pre>";
        let markdown = html_to_markdown(html);
        assert_eq!(
            markdown,
            "see [the **docs**](/doc)\n\n* one\n* two\n  1. nested\n\n```\nfn main() {\n    x\n}\n```"
        );
    }
    // 2-4. 텍스트·마크다운 변환 -----------------------------------------------
    #[test]
    fn keeps_marker_on_block_item() {
        let html = "<ul><li><div>A</div><div>B</div></li><li><button><span>C</span></button></li><li></li></ul>";
        assert_eq!(html_to_text(html), "* A\n  B\n* C");
    }
    // 2-5. 텍스트·마크다운 변환 -----------------------------------------------
    #[test]
    fn renders_tables() {
        let html = "<table><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></table>";
        assert_eq!(
            html_to_markdown(html),
            "| A | B |\n| --- | --- |\n| 1 | 2 |"
        );
        assert_eq!(html_to_text(html), "A | B\n1 | 2");
    }
    // 3. 깨진 마크업 ----------------------------------------------------------
    #[test]
    fn tolerates_broken_markup() {
        let html = "<p>one<p>two</span><div>three < four</div><p unterminated=\"x";
        assert_eq!(html_to_text(html), "one\n\ntwo\n\nthree < four");
    }
    // 4. 본문 추출 ------------------------------------------------------------
    #[test]
    fn extracts_readable_article() {
        let body = "Long article sentence, with commas, that keeps going for a while. ".repeat(6);
        let html = format!(
            "<html><head><title>Page</title></head><body><nav><a href=\"/\">Home</a></nav><div class=\"sidebar\"><p>{body}</p></div><div id=\"content\"><p>{body}</p><p>{body}</p></div><footer>foot</footer></body></html>"
        );
        let doc = html_readability(&html);
        assert_eq!(doc.title, "Page");
        assert!(doc.text.starts_with("Long article"), "{}", doc.text);
        assert!(!doc.text.contains("Home"));
        assert!(!doc.text.contains("foot"));
        assert_eq!(doc.length, doc.text.chars().count());
    }
    // 5-1. 깊은 중첩 ----------------------------------------------------------
    #[test]
    fn capped_depth_fits_default_stack() {
        // 기본 스레드 스택 2 MiB의 3/4
        let worker = std::thread::Builder::new()
            .stack_size(1536 * 1024)
            .spawn(|| {
                let shapes = [
                    "<div>",
                    "<pre>",
                    "<b>",
                    "<ul><li>",
                    "<blockquote>",
                    "<table><tr><td>",
                ];
                for open in shapes {
                    let html = format!("{}leaf", open.repeat(MAX_TREE_DEPTH * 2));
                    let rendered = [
                        html_to_text(&html),
                        html_to_markdown(&html),
                        html_readability(&html).text,
                    ];
                    assert!(rendered.iter().all(|text| text.contains("leaf")), "{open}");
                }
            })
            .unwrap();
        worker.join().unwrap();
    }
    // 5-2. 깊은 중첩 ----------------------------------------------------------
    #[test]
    fn survives_deep_nesting() {
        let depth = 100_000;
        let closed = format!(
            "{}deep text{}",
            "<div>".repeat(depth),
            "</div>".repeat(depth)
        );
        assert_eq!(html_to_text(&closed), "deep text");
        assert_eq!(html_to_markdown(&closed), "deep text");
        assert!(html_links(&closed, None).is_empty());
        let readable = html_readability(&closed);
        assert_eq!(readable.text, "deep text");
        // 끝 태그 짝 유지
        let resumed = format!("{closed}<ul><li>after</li></ul>");
        assert_eq!(html_to_text(&resumed), "deep text\n\n* after");
        for open in [
            "<div>",
            "<b>",
            "<ul><li>",
            "<blockquote>",
            "<a href=\"/x\">",
        ] {
            let unclosed = format!("{}leaf", open.repeat(depth));
            assert!(html_to_text(&unclosed).ends_with("leaf"), "{open}");
            assert!(html_to_markdown(&unclosed).contains("leaf"), "{open}");
            assert!(html_links(&unclosed, None).len() <= 1, "{open}");
        }
    }
    // 6. 대형 합성 문서 -------------------------------------------------------
    #[test]
    fn converts_large_synthetic_document() {
        let sections = 400;
        let mut content_html = String::from("<div id=\"content\">");
        let mut side_html = String::new();
        let mut content_text = Vec::new();
        let mut content_markdown = Vec::new();
        let mut readable_text = Vec::new();
        let mut side_text = Vec::new();
        let mut side_markdown = Vec::new();
        let mut doc_links = Vec::new();
        let mut side_links = Vec::new();
        for index in 0..sections {
            content_html.push_str(&format!(
                "<h2>Section {index}</h2>\
                 <p title='a &lt; b'>Paragraph {index}, with commas, entities &amp; a \
                 <a href=\"/doc/{index}?a=1&amp;b=2\">link {index}</a> plus enough words to pass the scoring floor.</p>\
                 <script>if (a < b) {{ write(\"</scr\" + \"ipt>\"); }}</SCRIPT>\
                 <p hidden>Hidden {index}, kept in plain text</p>"
            ));
            side_html.push_str(&format!(
                "<p>Sidebar {index}, short, noise, text, that, would, score, well, if, counted \
                 <a href=/side/{index}>side</a></p>"
            ));
            let heading = format!("Section {index}");
            let lead = format!("Paragraph {index}, with commas, entities & a");
            let tail = "plus enough words to pass the scoring floor.";
            let hidden = format!("Hidden {index}, kept in plain text");
            let paragraph = format!("{lead} link {index} {tail}");
            content_text.push(format!("{heading}\n\n{paragraph}\n\n{hidden}"));
            content_markdown.push(format!(
                "## {heading}\n\n{lead} [link {index}](/doc/{index}?a=1&b=2) {tail}\n\n{hidden}"
            ));
            readable_text.push(format!("{heading}\n\n{paragraph}"));
            let noise = format!(
                "Sidebar {index}, short, noise, text, that, would, score, well, if, counted"
            );
            side_text.push(format!("{noise} side"));
            side_markdown.push(format!("{noise} [side](/side/{index})"));
            doc_links.push(format!("https://ex.com/doc/{index}?a=1&b=2"));
            side_links.push(format!("https://ex.com/side/{index}"));
        }
        let html = format!(
            "<html><head><title>Synthetic &amp; Large</title>\
             <style>p > a {{ color: red; }}</style></head>\
             <body><nav class=\"menu\"><a href=\"/home\">Home</a></nav>{content_html}</div>\
             <div class=\"sidebar\"><div class=\"inner\">{side_html}</div></div>\
             <textarea>raw <b>not bold</b> &amp; text</TEXTAREA><footer>foot</footer></body></html>"
        );
        let raw_tail = "raw <b>not bold</b> & text\nfoot";

        assert_eq!(
            html_to_text(&html),
            format!(
                "Home\n\n{}\n\n{}\n\n{raw_tail}",
                content_text.join("\n\n"),
                side_text.join("\n\n")
            )
        );
        assert_eq!(
            html_to_markdown(&html),
            format!(
                "[Home](/home)\n\n{}\n\n{}\n\n{raw_tail}",
                content_markdown.join("\n\n"),
                side_markdown.join("\n\n")
            )
        );
        let mut links = vec!["https://ex.com/home".to_string()];
        links.extend(doc_links);
        links.extend(side_links);
        assert_eq!(html_links(&html, Some("https://ex.com/base/page")), links);
        let doc = html_readability(&html);
        assert_eq!(doc.title, "Synthetic & Large");
        assert_eq!(doc.text, readable_text.join("\n\n"));
        assert_eq!(doc.length, doc.text.chars().count());
    }
    // 7-1. 본문 뿌리 판정 -----------------------------------------------------
    #[test]
    fn readability_keeps_main_text() {
        let body = "Long article sentence, with commas, that keeps going for a while. ".repeat(6);
        let menu = "<div class=\"left-sidebar\"><p>Side entry</p></div>";
        let shapes = [
            // 본문 상자의 부모 class 에 sidebar
            format!(
                "<body class=\"page-layout\"><div class=\"layout__2-sidebars-inline reference-layout\">{menu}<main class=\"layout__content\"><p>{body}</p></main></div></body>"
            ),
            // 유틸리티 class 값의 banner
            format!(
                "<body><a href=\"#content\">Skip to main content</a><div class=\"flex pt-[calc(10rem+var(--banner-height,2.5rem))] lg:pt-10\"><div id=\"content-area\"><p>{body}</p></div></div></body>"
            ),
            format!(
                "<body class=\"home has-sidebar\">{menu}<div class=\"wrap\"><p>{body}</p></div></body>"
            ),
            format!(
                "<body><form id=\"aspnetForm\" action=\"/\"><input type=\"hidden\">{menu}<div><p>{body}</p></div></form></body>"
            ),
            // 절마다 나뉜 문서
            format!(
                "<body>{menu}<section><h2>One</h2><p>{body}</p></section><section><h2>Two</h2><p>{body}</p></section></body>"
            ),
            // 도입부가 큰 상자 밖에 있는 문서
            format!(
                "<body>{menu}<h2>Names</h2><p>{body}</p><div id=\"names-table\">{}</div></body>",
                format!("<p>{body}</p>").repeat(8)
            ),
            // 본문 안 알림 상자
            format!(
                "<body>{menu}<main><article><p>{body}</p><aside class=\"note\"><p>Note text to keep.</p></aside></article></main></body>"
            ),
        ];
        for html in &shapes {
            let paragraphs = html.matches(&body).count();
            let doc = html_readability(html);
            assert_eq!(doc.text.matches(body.trim()).count(), paragraphs, "{html}");
            assert!(!doc.text.contains("Side entry"), "{html}");
            assert_eq!(doc.text.contains("Note"), html.contains("Note"), "{html}");
        }
    }
    // 7-2. 본문 뿌리 판정 -----------------------------------------------------
    #[test]
    fn readability_keeps_code_comments() {
        let body = "Explains the listing below, at length, for readers. ".repeat(6);
        let html = format!(
            "<main><p>{body}</p><pre><code><span class=\"hljs-comment\">// keep me</span>\nrun();</code></pre></main>"
        );
        let doc = html_readability(&html);
        assert!(doc.text.ends_with("// keep me\nrun();"), "{}", doc.text);
    }
    // 7-3. 본문 뿌리 판정 -----------------------------------------------------
    #[test]
    fn readability_never_returns_empty_page() {
        let html = "<title>T</title><body><div class=\"widget\"><p>Only short text.</p></div>";
        assert_eq!(html_readability(html).text, "Only short text.");
        // 댓글이 본문인 토론 문서
        let reply = "A reply with enough words to be the actual content of this page. ";
        let html = format!(
            "<body><h1>Thread</h1><p>Intro line.</p>{}</body>",
            format!("<div class=\"comment\"><p>{reply}</p></div>").repeat(8)
        );
        let doc = html_readability(&html);
        assert_eq!(doc.text.matches(reply.trim()).count(), 8, "{}", doc.text);
    }
    // 8. 생략된 head 끝 태그 --------------------------------------------------
    #[test]
    fn renders_page_without_head_end_tag() {
        let expected = "Body text";
        for html in [
            "<html><head><title>T</title><body><p>Body text</p></body></html>",
            "<html><head><meta charset=utf-8><p>Body text</p>",
            "<head><title>T</title>Body text",
        ] {
            assert_eq!(html_to_text(html), expected, "{html}");
            assert_eq!(html_to_markdown(html), expected, "{html}");
            assert_eq!(html_readability(html).text, expected, "{html}");
        }
    }
    // 9-1. 표 구조 ------------------------------------------------------------
    #[test]
    fn keeps_cells_in_wrapped_rows() {
        let expected = "Sizes\n\n| A | B |\n| --- | --- |\n| 1 | 2 |";
        for html in [
            "<table><caption>Sizes</caption><form><tr><th>A</th><th>B</th></tr><tr><td>1</td><td>2</td></tr></form></table>",
            "<table><caption>Sizes<tr><form><th>A<th>B</form><tr><td>1<td>2</table>",
            "<table><caption>Sizes</caption><th>A</th><th>B</th><tr><td>1</td><td>2</td></tr></table>",
        ] {
            assert_eq!(html_to_markdown(html), expected, "{html}");
        }
        // 표 밖 끝 태그·표 안 직접 텍스트
        let html =
            "<div><table><tr><td>x</div>y</td></tr>stray<tr><td>z</td></tr></table>end</div>";
        assert_eq!(html_to_text(html), "xy\nstray\nz\n\nend");
    }
    // 9-2. 표 구조 ------------------------------------------------------------
    #[test]
    fn keeps_code_lines_in_cells() {
        let html = "<table><tr><td><pre>1\n2</pre></td><td><pre>fn main() {\n    a | b\n}</pre></td></tr></table>";
        assert_eq!(html_to_text(html), "1\n2\n\nfn main() {\n    a | b\n}");
        assert_eq!(
            html_to_markdown(html),
            "```\n1\n2\n```\n\n```\nfn main() {\n    a | b\n}\n```"
        );
        // 배치용 표 안의 데이터 표
        let nested = "<table><tr><td>Menu</td><td><table><tr><td>a|b</td><td>c<br>d</td></tr></table></td></tr></table>";
        assert_eq!(
            html_to_markdown(nested),
            "Menu\n\n| a\\|b | c d |\n| --- | --- |"
        );
    }
    // 9-3. 표 구조 ------------------------------------------------------------
    #[test]
    fn keeps_code_free_of_link_marks() {
        let html = "<pre>fn <a href=\"/new\">new</a>()<br><br><br>x</pre>";
        assert_eq!(html_to_markdown(html), "```\nfn new()\n\n\nx\n```");
    }
    // 10. 문자 참조 -----------------------------------------------------------
    #[test]
    fn decodes_character_references() {
        let html = "<p>caf&eacute; a &le; b &frac12; &NotEqualTilde; &copy 2026 &notit; &#x80; &#0; &#xD800; &AMP;lt; a&b=c</p>";
        assert_eq!(
            html_to_text(html),
            "café a ≤ b ½ ≂̸ © 2026 ¬it; € \u{fffd} \u{fffd} &lt; a&b=c"
        );
        // 속성의 쿼리 키는 원문 유지
        let html = "<a href=\"/q?a=1&copy=2&lt=3&amp;d=&eacute;\">x</a>";
        assert_eq!(html_links(html, None), vec!["/q?a=1&copy=2&lt=3&d=é"]);
    }
    // 11. 기준 주소 -----------------------------------------------------------
    #[test]
    fn resolves_links_against_base_element() {
        let html =
            "<head><base href=\"/docs/v2/\"></head><a href=\"intro\">i</a><a href=\"/top\">t</a>";
        assert_eq!(
            html_links(html, Some("https://ex.com/a/b")),
            vec!["https://ex.com/docs/v2/intro", "https://ex.com/top"]
        );
        assert_eq!(html_links(html, None), vec!["intro", "/top"]);
        let html = "<base href=\"https://cdn.ex.com/x/\"><a href=\"y\">y</a>";
        assert_eq!(html_links(html, None), vec!["https://cdn.ex.com/x/y"]);
    }
    #[test]
    fn markdown_addresses_become_absolute() {
        let page = Some("https://ex.com/a/b?q=1");
        let html = "<p><a href=\"c\">c</a> <a href=\"?q=2\">q</a> <a href=\"#s\">s</a> \
                    <a href=\"mailto:x@example.com\">m</a> <a href=\"//cdn.ex.com/z\">z</a></p><p><img src=\"/i.png\" alt=\"i\"> \
                    <img src=\"data:image/gif;base64,R0\" alt=\"d\"></p>\
                    <table><tr><td><a href=\"r1\">r</a></td><td><img src=\"r2\" alt=\"r\"></td></tr></table>\
                    <p><a href=\"after\">t</a></p>";
        assert_eq!(
            html_to_markdown_at(html, page),
            "[c](https://ex.com/a/c) [q](https://ex.com/a/b?q=2) s [m](mailto:x@example.com) \
             [z](https://cdn.ex.com/z)\n\n![i](https://ex.com/i.png) \
             ![d](data:image/gif;base64,R0)\n\n| [r](https://ex.com/a/r1) | ![r](https://ex.com/a/r2) |\n\
             | --- | --- |\n\n[t](https://ex.com/a/after)"
        );
        assert!(html_to_markdown(html).starts_with("[c](c) [q](?q=2)"));

        // <base href> 우선, 기준 없는 절대 base 도 사용
        let html = "<base href=\"/docs/\"><a href=\"y\">y</a>";
        assert_eq!(
            html_to_markdown_at(html, page),
            "[y](https://ex.com/docs/y)"
        );
        assert_eq!(html_to_markdown(html), "[y](y)");
        let html = "<base href=\"https://cdn.ex.com/x/\"><a href=\"y\">y</a>";
        assert_eq!(html_to_markdown(html), "[y](https://cdn.ex.com/x/y)");
    }
    #[test]
    fn long_base_cannot_inflate_markdown() {
        let base = format!("https://e.com/{}/", "a".repeat(2_000));
        for cell in [
            "<a href=x>x</a>",
            "<img src=x alt=x>",
            "<tr><td><a href=x>x</a>",
        ] {
            let html = format!("<base href='{base}'>{}", cell.repeat(8_000));
            for page in [None, Some("https://ex.com/")] {
                let length = html_to_markdown_at(&html, page).len();
                assert!(length < html.len() * 20 + 65_536, "{cell}: {length}");
            }
        }
    }
    // 12. 짧은 주석 -----------------------------------------------------------
    #[test]
    fn closes_abrupt_comments() {
        for comment in ["<!-->", "<!--->", "<!---->", "<!-- a > b -->", "<!--x--!>"] {
            let html = format!("<p>before{comment} after</p><!-- tail --><p>end</p>");
            assert_eq!(html_to_text(&html), "before after\n\nend", "{comment}");
        }
    }
    // 13-1. 적대적 입력 -------------------------------------------------------
    #[test]
    fn conversion_time_grows_linearly() {
        let count = 1_000;
        type Shape = (&'static str, fn(usize) -> String);
        let shapes: [Shape; 11] = [
            ("stray end tags", |n| "<div>".repeat(n) + &"</x>".repeat(n)),
            ("cells in divs", |n| {
                "<div>".repeat(n) + &"<td></td>".repeat(n)
            }),
            ("items in spans", |n| {
                "<span>".repeat(n) + &"<li>x".repeat(n)
            }),
            ("nested quotes", |n| {
                "<blockquote>".repeat(250) + &"x<br>".repeat(n)
            }),
            ("nested tables", |n| {
                "<table><tr><td>".repeat(80) + &"x<br>".repeat(n)
            }),
            ("nested paragraphs", |n| {
                "<td><blockquote>".repeat(120) + &"word, ".repeat(n)
            }),
            ("open comments", |n| "<!--".repeat(n)),
            ("open attributes", |n| "<a b='".repeat(n)),
            ("ampersands", |n| "&#x&notanentity".repeat(n)),
            ("long base", |n| {
                format!("<base href='https://e.com/{}/'>", "a".repeat(n))
                    + &"<a href=x>x</a>".repeat(n)
            }),
            ("streamed parts", |n| {
                (0..n)
                    .map(|part| format!("<i id=s{part}>w</i><template for=s{part}>x</template>"))
                    .collect()
            }),
        ];
        let run_all_modes = |html: &str| {
            let started = std::time::Instant::now();
            let output_len = html_to_text(html).len()
                + html_to_markdown(html).len()
                + html_links(html, Some("https://ex.com/")).concat().len()
                + html_readability(html).text.len();
            (started.elapsed().as_secs_f64(), output_len)
        };
        for (name, build_page) in shapes {
            let small = build_page(count);
            let large = build_page(count * 8);
            let fastest = |html: &str| {
                (0..3)
                    .map(|_| run_all_modes(html).0)
                    .fold(f64::MAX, f64::min)
            };
            // 선형 8배, 제곱 64배
            let growth = fastest(&large) / fastest(&small).max(0.0005);
            assert!(growth < 28.0, "{name}: {growth:.1}x time for 8x input");
            let output_len = run_all_modes(&large).1;
            assert!(
                output_len < large.len() * 32 + 65_536,
                "{name}: {output_len}"
            );
        }
    }
    // 13-2. 적대적 입력 -------------------------------------------------------
    #[test]
    fn line_prefixes_stay_within_input_size() {
        let lines = 50_000;
        let html = "<blockquote>".repeat(250) + &"x<br>".repeat(lines);
        for text in [html_to_text(&html), html_to_markdown(&html)] {
            assert!(text.len() < html.len() * 4, "{}", text.len());
            assert_eq!(text.matches('x').count(), lines);
        }
        let list = "<ol start=9223372036854775807><li>a<li>b</ol>";
        assert_eq!(html_to_text(list).lines().count(), 2);
    }
    // 14-1. 나중에 온 조각 ----------------------------------------------------
    #[test]
    fn streamed_part_takes_its_seat() {
        let post = "Opening words of the post. ".repeat(12);
        let html = format!(
            "<html><body><main><h1>Post</h1><p>{post}</p><x-seat id=\"s1\"><p>Loading</p></x-seat><p>End</p></main></body></html>\
             <template for=\"s1\"><p>First <a href=\"/r1\">reply</a></p><p>Second reply</p></template>\
             <template id=\"form\"><p>unused</p></template>"
        );
        let post = post.trim();
        let text = format!("Post\n\n{post}\n\nFirst reply\n\nSecond reply\n\nEnd");
        assert_eq!(html_to_text(&html), text);
        assert_eq!(html_readability(&html).text, text);
        assert_eq!(
            html_to_markdown(&html),
            format!("# Post\n\n{post}\n\nFirst [reply](/r1)\n\nSecond reply\n\nEnd")
        );
        assert_eq!(html_links(&html, None), ["/r1"]);
    }
    // 14-2. 나중에 온 조각 ----------------------------------------------------
    #[test]
    fn streamed_parts_are_shown_once_wherever_they_belong() {
        let long_seat = format!("<ul id=x><li>{}</ul>", "kept ".repeat(60));
        let long_text = format!("* {}\n\nrow", "kept ".repeat(60).trim());
        let said = format!("<p>{}</p>", "said ".repeat(60));
        for (html, expected) in [
            // 자리 없음, 이름 없음
            (
                "<p>a</p><template for=x><p>b</p></template><p>c</p>",
                "a\n\nb\n\nc",
            ),
            ("<p>a</p><template for><p>b</p></template>", "a"),
            // 자리보다 먼저 온 조각
            (
                "<template for=x><p>b</p></template><p>a</p><i id=x></i><p>c</p>",
                "a\n\nb\n\nc",
            ),
            // 조각 안의 자리
            (
                "<i id=x></i><p>z</p><template for=x><p>a</p><i id=y>wait</i></template><template for=y><p>b</p></template>",
                "a\n\nb\n\nz",
            ),
            // 서로의 안에 있는 자리, 자기 안의 자리
            (
                "<template for=x><p>a</p><i id=y></i></template><template for=y><p>b</p><i id=x></i></template>",
                "b\n\na",
            ),
            ("<template for=x><p>a</p><i id=x>b</i></template>", "a\n\nb"),
            // 사라진 자리 안의 자리
            (
                "<i id=x>wait<b id=y></b></i><p>z</p><template for=y><p>b</p></template><template for=x><p>a</p></template>",
                "a\n\nz\n\nb",
            ),
            (
                "<template for=y><p>b</p></template><i id=x>wait<b id=y></b></i><p>z</p><template for=x><p>a</p></template>",
                "a\n\nz\n\nb",
            ),
            // 표시하지 않는 요소 안의 자리
            (
                "<template><i id=x></i></template><p>a</p><template for=x><p>b</p></template>",
                "a\n\nb",
            ),
            // 표의 행
            (
                "<table><tr><th>H</th></tr><tr id=x><td>wait</td></tr></table><template for=x><tr><td>1</td></tr><tr><td>2</td></tr></template>",
                "H\n1\n2",
            ),
            // 글이 많은 자리는 유지
            (
                &format!("{long_seat}<template for=x><p>row</p></template>"),
                &long_text,
            ),
            // 조각 안에 미뤄 둔 긴 글만 표시
            (
                &format!(
                    "<template for=x><p>a</p><template id=t>{said}</template><template><p>menu</p></template></template>"
                ),
                &format!("a\n\n{}", "said ".repeat(60).trim()),
            ),
            (&format!("<p>a</p><template id=t>{said}</template>"), "a"),
        ] {
            assert_eq!(html_to_text(html), expected, "{html}");
        }
    }
    // 14-3. 나중에 온 조각 ----------------------------------------------------
    #[test]
    fn chained_parts_stay_within_the_depth_limit() {
        let worker = std::thread::Builder::new()
            .stack_size(1536 * 1024)
            .spawn(|| {
                let depth = MAX_TREE_DEPTH - 6;
                let mut html = "<i id=p0></i>".to_string();
                for part in 0..60 {
                    html.push_str(&format!(
                        "<template for=p{part}>{}<i id=p{}></i>{}</template>",
                        "<div>".repeat(depth),
                        part + 1,
                        "</div>".repeat(depth)
                    ));
                }
                html.push_str("<template for=p60>leaf</template>");
                assert_eq!(html_to_text(&html), "leaf");
                assert_eq!(html_to_markdown(&html), "leaf");
                assert_eq!(html_readability(&html).text, "leaf");
            })
            .unwrap();
        worker.join().unwrap();
    }
}

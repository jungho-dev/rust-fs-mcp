//! dom.rs
//! core::web::dom
//!
//! Flat pre-order HTML tree whose text and attributes are spans of the source.
//! Every open-element lookup is O(1), so hostile nesting cannot make parsing quadratic.
//! Content that a page streams later in <template for="name"> moves to the element with that id.
//!

use std::borrow::Cow;
use std::collections::HashMap;

use super::entities::decode_entities;

pub(super) const SKIP_TAGS: &[&str] = &[
    "head", "script", "style", "noscript", "template", "svg", "math", "iframe", "object", "canvas",
    "select", "datalist", "title",
];
const VOID_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];
const HEAD_TAGS: &[&str] = &[
    "base", "basefont", "bgsound", "link", "meta", "noframes", "noscript", "script", "style",
    "template", "title",
];
const P_CLOSERS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "details",
    "div",
    "dl",
    "fieldset",
    "figure",
    "footer",
    "form",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "ul",
];
const TABLE_TAGS: &[&str] = &[
    "caption", "table", "tbody", "td", "tfoot", "th", "thead", "tr",
];
// 끝 태그가 넘지 못하는 요소
const SCOPE_TAGS: &[&str] = &[
    "caption", "marquee", "object", "table", "td", "template", "th",
];
const KEPT_ATTRS: &[&str] = &[
    "alt",
    "aria-hidden",
    "class",
    "content",
    "for",
    "hidden",
    "href",
    "id",
    "name",
    "property",
    "role",
    "src",
    "start",
];
// 자리에 옮겨진 <template for> 의 이름 (일반 template 과 달리 표시)
const PLACED_PART: &str = "#part";
// 이보다 긴 자리의 글은 로딩 문구로 보지 않음
const MAX_FILLER_LEN: u32 = 200;
// 이보다 긴 셀은 배치용 표로 봄
const MAX_INLINE_CELL_LEN: u32 = 2000;
// 트리 깊이 상한 (재귀 스택 보호)
pub(super) const MAX_TREE_DEPTH: usize = 256;

// 1. 트리 ---------------------------------------------------------------------
#[derive(Clone, Copy)]
enum NodeKind {
    Element { tag: u32, first_attr: u32 },
    Text { start: u32, end: u32 },
}
struct Node {
    kind: NodeKind,
    parent: u32,
    // 하위 트리 끝 (다음 형제 자리)
    end: u32,
    text_len: u32,
    holds_cells: bool,
    holds_blocks: bool,
}
struct AttrSpan {
    owner: u32,
    key: u8,
    start: u32,
    end: u32,
}
// nodes[0] 은 가상 루트, 노드 순서 = 문서 순서
pub(super) struct Document<'a> {
    html: &'a str,
    nodes: Vec<Node>,
    tags: Vec<Cow<'a, str>>,
    attrs: Vec<AttrSpan>,
}
impl Document<'_> {
    pub(super) fn node_count(&self) -> usize {
        self.nodes.len()
    }
    pub(super) fn source_len(&self) -> usize {
        self.html.len()
    }
    pub(super) fn parent(&self, id: usize) -> usize {
        self.nodes[id].parent as usize
    }
    pub(super) fn end(&self, id: usize) -> usize {
        self.nodes[id].end as usize
    }
    // 하위 원문 글자 바이트 (SKIP_TAGS 제외)
    pub(super) fn text_len(&self, id: usize) -> usize {
        self.nodes[id].text_len as usize
    }
    pub(super) fn holds_cells(&self, id: usize) -> bool {
        self.nodes[id].holds_cells
    }
    pub(super) fn holds_blocks(&self, id: usize) -> bool {
        self.nodes[id].holds_blocks
    }
    // 텍스트 노드는 빈 이름
    pub(super) fn tag(&self, id: usize) -> &str {
        match self.nodes[id].kind {
            NodeKind::Element { tag, .. } => &self.tags[tag as usize],
            NodeKind::Text { .. } => "",
        }
    }
    pub(super) fn text(&self, id: usize) -> Option<Cow<'_, str>> {
        match self.nodes[id].kind {
            NodeKind::Element { .. } => None,
            NodeKind::Text { start, end } => {
                let raw = &self.html[start as usize..end as usize];
                Some(decode_entities(raw, false))
            }
        }
    }
    pub(super) fn attr(&self, id: usize, name: &str) -> Option<String> {
        let NodeKind::Element { first_attr, .. } = self.nodes[id].kind else {
            return None;
        };
        let span = self.attrs[first_attr as usize..]
            .iter()
            .take_while(|span| span.owner as usize == id)
            .find(|span| KEPT_ATTRS[usize::from(span.key)] == name)?;
        let raw = &self.html[span.start as usize..span.end as usize];
        Some(decode_entities(raw, true).trim().to_string())
    }
    pub(super) fn children(&self, id: usize) -> impl Iterator<Item = usize> + '_ {
        let limit = self.end(id);
        let mut next = id + 1;
        std::iter::from_fn(move || {
            let child = next;
            if child >= limit {
                return None;
            }
            next = self.end(child);
            Some(child)
        })
    }
}

// 2. 열린 요소 추적 -----------------------------------------------------------
struct OpenElement {
    node: u32,
    tag: u32,
    // 같은 이름의 바깥 자리
    shadowed: u32,
}
struct TreeBuilder<'a> {
    doc: Document<'a>,
    tag_ids: HashMap<Cow<'a, str>, u32>,
    stack: Vec<OpenElement>,
    // 이름별 가장 안쪽 자리 (0 = 없음)
    innermost: Vec<u32>,
    scopes: Vec<u32>,
}
impl<'a> TreeBuilder<'a> {
    fn new(html: &'a str) -> Self {
        let bytes = html.as_bytes();
        let node_estimate = memchr::memchr2_iter(b'<', b'>', bytes)
            .filter(|&index| match bytes.get(index + 1) {
                Some(next) if bytes[index] == b'<' => next.is_ascii_alphabetic(),
                Some(next) => *next != b'<',
                None => false,
            })
            .count();
        let mut builder = Self {
            doc: Document {
                html,
                nodes: Vec::with_capacity(node_estimate + 2),
                tags: Vec::new(),
                attrs: Vec::new(),
            },
            tag_ids: HashMap::new(),
            stack: Vec::new(),
            innermost: Vec::new(),
            scopes: Vec::new(),
        };
        let (tag, _) = builder.intern_tag("#root");
        builder.append_node(NodeKind::Element { tag, first_attr: 0 });
        builder.stack.push(OpenElement {
            node: 0,
            tag,
            shadowed: 0,
        });
        builder
    }
    fn intern_tag(&mut self, raw: &'a str) -> (u32, Cow<'a, str>) {
        let name = if raw.bytes().any(|byte| byte.is_ascii_uppercase()) {
            Cow::Owned(raw.to_ascii_lowercase())
        } else {
            Cow::Borrowed(raw)
        };
        if let Some(&tag) = self.tag_ids.get(&name) {
            return (tag, name);
        }
        let tag = self.doc.tags.len() as u32;
        self.doc.tags.push(name.clone());
        self.tag_ids.insert(name.clone(), tag);
        self.innermost.push(0);
        (tag, name)
    }
    fn append_node(&mut self, kind: NodeKind) -> u32 {
        let id = self.doc.nodes.len() as u32;
        let parent = match self.stack.len() {
            0 => 0,
            depth => self.stack[(depth - 1).min(MAX_TREE_DEPTH)].node,
        };
        self.doc.nodes.push(Node {
            kind,
            parent,
            end: id + 1,
            text_len: 0,
            holds_cells: false,
            holds_blocks: false,
        });
        id
    }
    fn find_open(&self, names: &[&str]) -> usize {
        names
            .iter()
            .filter_map(|name| self.tag_ids.get(*name))
            .map(|&tag| self.innermost[tag as usize] as usize)
            .max()
            .unwrap_or(0)
    }
    fn is_top(&self, name: &str) -> bool {
        self.stack
            .last()
            .is_some_and(|open| self.doc.tags[open.tag as usize] == name)
    }
    fn open_element(&mut self, node: u32, tag: u32, name: &str) {
        let index = self.stack.len() as u32;
        let shadowed = std::mem::replace(&mut self.innermost[tag as usize], index);
        self.stack.push(OpenElement {
            node,
            tag,
            shadowed,
        });
        if SCOPE_TAGS.contains(&name) {
            self.scopes.push(index);
        }
    }
    fn close_down_to(&mut self, depth: usize) {
        while self.stack.len() > depth.max(1) {
            let Some(open) = self.stack.pop() else {
                return;
            };
            self.innermost[open.tag as usize] = open.shadowed;
            if self.scopes.last() == Some(&(self.stack.len() as u32)) {
                self.scopes.pop();
            }
        }
    }
    fn append_text(&mut self, start: usize, end: usize) {
        if start >= end {
            return;
        }
        // </head> 생략
        if self.is_top("head") && !self.doc.html[start..end].trim_start().is_empty() {
            self.close_down_to(self.stack.len() - 1);
        }
        self.append_node(NodeKind::Text {
            start: start as u32,
            end: end as u32,
        });
    }
    // 시작 태그의 암시적 닫힘
    fn close_implied(&mut self, name: &str) {
        // 1. </head> 생략
        if self.is_top("head") && !HEAD_TAGS.contains(&name) {
            self.close_down_to(self.stack.len() - 1);
        }

        // 2. 문단, 닫히지 않은 svg·math
        if P_CLOSERS.contains(&name) {
            let foreign = self.find_open(&["svg", "math"]);
            if foreign > self.find_open(&["foreignobject", "annotation-xml", "desc"]) {
                self.close_down_to(foreign);
            }
            if self.is_top("p") {
                self.close_down_to(self.stack.len() - 1);
            }
        }

        // 3. 표 구획
        let table_context: &[&str] = match name {
            "caption" | "colgroup" | "tbody" | "tfoot" | "thead" => &["table", "template"],
            "tr" => &["table", "tbody", "template", "tfoot", "thead"],
            "td" | "th" => &["table", "tbody", "template", "tfoot", "thead", "tr"],
            _ => &[],
        };
        let context = self.find_open(table_context);
        if context > 0 {
            self.close_down_to(context + 1);
            return;
        }

        // 4. 목록, 표 밖의 행·셀
        let (targets, boundaries): (&[&str], &[&str]) = match name {
            "li" => (&["li"], &["menu", "ol", "ul"]),
            "dd" | "dt" => (&["dd", "dt"], &["dl"]),
            "option" => (&["option"], &["datalist", "optgroup", "select"]),
            "tr" => (&["tr"], &[]),
            "td" | "th" => (&["td", "th"], &["tr"]),
            _ => return,
        };
        let scope = if TABLE_TAGS.contains(&name) {
            0
        } else {
            self.scopes.last().map_or(0, |&index| index as usize)
        };
        let target = self.find_open(targets);
        if target > self.find_open(boundaries).max(scope) {
            self.close_down_to(target);
        }
    }
    fn close_element(&mut self, tag: u32, name: &str) {
        let floor = if TABLE_TAGS.contains(&name) {
            self.find_open(&["table", "template"])
        } else {
            self.scopes.last().map_or(0, |&index| index as usize)
        };
        let target = self.innermost[tag as usize] as usize;
        if target > 0 && target >= floor {
            self.close_down_to(target);
        }
    }
    // 속성 구간 기록, (태그 끝, 자체 닫힘) 반환
    fn read_attributes(&mut self, name_end: usize) -> (usize, bool) {
        let html = self.doc.html;
        let bytes = html.as_bytes();
        let owner = self.doc.nodes.len() as u32;
        let mut seen = [false; KEPT_ATTRS.len()];
        let mut self_closing = false;
        let mut pos = name_end;
        while pos < bytes.len() {
            // 1. 태그 끝·구분자
            match bytes[pos] {
                b'>' => return (pos + 1, self_closing),
                b'/' => {
                    self_closing = true;
                    pos += 1;
                    continue;
                }
                byte if byte.is_ascii_whitespace() => {
                    pos += 1;
                    continue;
                }
                _ => self_closing = false,
            }

            // 2. 속성 이름
            let key_start = pos;
            pos += 1;
            while pos < bytes.len()
                && !bytes[pos].is_ascii_whitespace()
                && !matches!(bytes[pos], b'>' | b'=' | b'/')
            {
                pos += 1;
            }
            let key = &bytes[key_start..pos];
            while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                pos += 1;
            }

            // 3. 속성 값
            let mut span = (pos, pos);
            if bytes.get(pos) == Some(&b'=') {
                pos += 1;
                while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
                    pos += 1;
                }
                let quote = bytes
                    .get(pos)
                    .copied()
                    .filter(|byte| matches!(byte, b'"' | b'\''));
                let start = pos + usize::from(quote.is_some());
                let value_len = bytes[start..]
                    .iter()
                    .position(|&byte| match quote {
                        Some(quote) => byte == quote,
                        None => byte.is_ascii_whitespace() || byte == b'>',
                    })
                    .unwrap_or(bytes.len() - start);
                span = (start, start + value_len);
                pos = (span.1 + usize::from(quote.is_some())).min(bytes.len());
            }

            // 4. 쓰는 속성만 보관 (첫 값 우선)
            let kept = KEPT_ATTRS
                .iter()
                .position(|name| name.as_bytes().eq_ignore_ascii_case(key));
            if let Some(index) = kept
                && !std::mem::replace(&mut seen[index], true)
            {
                self.doc.attrs.push(AttrSpan {
                    owner,
                    key: index as u8,
                    start: span.0 as u32,
                    end: span.1 as u32,
                });
            }
        }
        (bytes.len(), self_closing)
    }
    // 나중에 온 조각(<template for="이름">)을 같은 id 의 자리로 옮김, 자리가 없으면 온 곳에 표시
    fn place_streamed_parts(&mut self) {
        let Some(&template) = self.tag_ids.get("template") else {
            return;
        };
        let doc = &self.doc;
        let count = doc.node_count();
        let part_name = |id: usize| match doc.nodes[id].kind {
            NodeKind::Element { tag, .. } if tag == template => {
                doc.attr(id, "for").filter(|name| !name.is_empty())
            }
            _ => None,
        };
        if !(0..count).any(|id| part_name(id).is_some()) {
            return;
        }

        // 1. 하위 범위·글자 수
        let mut ends: Vec<usize> = (1..=count).collect();
        let mut text_lens = vec![0u32; count];
        for id in (1..count).rev() {
            if let NodeKind::Text { start, end } = doc.nodes[id].kind {
                text_lens[id] = doc.html[start as usize..end as usize].trim().len() as u32;
            }
            let parent = doc.parent(id);
            ends[parent] = ends[parent].max(ends[id]);
            let tag = doc.tag(id);
            if tag == "template" || !SKIP_TAGS.contains(&tag) {
                text_lens[parent] += text_lens[id];
            }
        }

        // 2. 조각과 id 있는 요소 (표시하지 않는 요소의 안쪽 제외)
        let mut parts: HashMap<String, usize> = HashMap::new();
        let mut is_part = vec![false; count];
        let mut named: Vec<(usize, String)> = Vec::new();
        let mut streamed_end = 0;
        let mut id = 1;
        while id < count {
            let tag = doc.tag(id);
            if let Some(name) = part_name(id) {
                is_part[id] = true;
                streamed_end = streamed_end.max(ends[id]);
                parts.entry(name).or_insert(id);
            } else if tag == "template" && id < streamed_end && text_lens[id] > MAX_FILLER_LEN {
                // 조각 안에 미뤄 둔 긴 글은 그 자리에 표시
                is_part[id] = true;
            } else if tag != "head" && SKIP_TAGS.contains(&tag) {
                id = ends[id];
                continue;
            } else if let Some(name) = doc.attr(id, "id") {
                named.push((id, name));
            }
            id += 1;
        }

        // 3. 조각마다 자리 하나 (서로 품은 관계 제외)
        let mut part_at: HashMap<usize, usize> = HashMap::new();
        let mut seat_of: HashMap<usize, usize> = HashMap::new();
        for (seat, name) in named {
            let Some(&part) = parts.get(&name) else {
                continue;
            };
            let is_apart = ends[seat] <= part || ends[part] <= seat;
            if is_apart && !seat_of.contains_key(&part) {
                part_at.insert(seat, part);
                seat_of.insert(part, seat);
            }
        }
        let mut seated_parts: Vec<usize> = seat_of.keys().copied().collect();
        seated_parts.sort_unstable();
        let mut unplaced = seated_parts.into_iter();

        // 4. 옮긴 순서대로 노드 재구성
        // - 남은 구간의 (다음 노드, 끝, 첫 노드의 새 부모)
        let part_tag = self.intern_tag(PLACED_PART).0;
        let old_nodes = std::mem::take(&mut self.doc.nodes);
        let mut nodes: Vec<Node> = Vec::with_capacity(count);
        let mut depths: Vec<usize> = Vec::with_capacity(count);
        let mut new_ids = vec![u32::MAX; count];
        let mut is_placed = vec![false; count];
        let mut spans: Vec<(usize, usize, Option<u32>)> = vec![(0, count, Some(0))];
        loop {
            let Some((next, limit, new_parent)) = spans.last_mut() else {
                // 함께 사라진 자리의 조각은 문서 끝
                let Some(part) = unplaced.find(|&part| !is_placed[part]) else {
                    break;
                };
                is_placed[part] = true;
                spans.push((part, ends[part], Some(0)));
                continue;
            };
            let id = *next;
            if id >= *limit {
                spans.pop();
                continue;
            }

            // 4-1. 제자리에서 만난 조각 (이미 옮겼거나 자리가 뒤에 있으면 통과)
            let moved_parent = new_parent.take();
            if moved_parent.is_none()
                && let Some(&seat) = seat_of.get(&id)
            {
                if is_placed[id] || seat > id {
                    *next = ends[id];
                    continue;
                }
                is_placed[id] = true;
            }
            let old_parent = old_nodes[id].parent as usize;
            let parent = moved_parent.unwrap_or(new_ids[old_parent]);

            // 4-2. 자리를 조각으로 교체, 글이 많은 자리는 남기고 뒤에 이음
            if let Some(&part) = part_at.get(&id)
                && !is_placed[part]
            {
                is_placed[part] = true;
                *next = ends[id];
                spans.push((part, ends[part], Some(parent)));
                if text_lens[id] > text_lens[part].max(MAX_FILLER_LEN) {
                    spans.push((id, ends[id], Some(parent)));
                }
                continue;
            }

            // 4-3. 노드 이동 (깊이 상한 유지)
            *next = id + 1;
            let new_id = nodes.len() as u32;
            let parent = match depths.get(parent as usize) {
                Some(&depth) if depth > MAX_TREE_DEPTH => nodes[parent as usize].parent,
                _ => parent,
            };
            let kind = match old_nodes[id].kind {
                NodeKind::Element { first_attr, .. } if is_part[id] => NodeKind::Element {
                    tag: part_tag,
                    first_attr,
                },
                kind => kind,
            };
            depths.push(depths.get(parent as usize).map_or(0, |depth| depth + 1));
            new_ids[id] = new_id;
            nodes.push(Node {
                kind,
                parent,
                end: new_id + 1,
                text_len: 0,
                holds_cells: false,
                holds_blocks: false,
            });
        }
        self.doc.nodes = nodes;
        for span in &mut self.doc.attrs {
            span.owner = new_ids[span.owner as usize];
        }
    }
    // 하위 트리 범위·글자 수·표 표식 집계
    fn finish_document(mut self) -> Document<'a> {
        self.place_streamed_parts();
        for id in (1..self.doc.nodes.len()).rev() {
            let node = &self.doc.nodes[id];
            let (parent, end) = (node.parent as usize, node.end);
            let (mut text_len, mut holds_cells, mut holds_blocks) =
                (node.text_len, node.holds_cells, node.holds_blocks);
            match node.kind {
                NodeKind::Text { start, end } => {
                    let raw = &self.doc.html[start as usize..end as usize];
                    text_len = raw.trim().len() as u32;
                }
                NodeKind::Element { tag, .. } => match &*self.doc.tags[tag as usize] {
                    "tr" => holds_cells = true,
                    "td" | "th" => {
                        holds_cells = true;
                        holds_blocks |= text_len > MAX_INLINE_CELL_LEN;
                    }
                    "table" => (holds_cells, holds_blocks) = (false, true),
                    "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "pre" => holds_blocks = true,
                    name if SKIP_TAGS.contains(&name) => {
                        (text_len, holds_cells, holds_blocks) = (0, false, false);
                    }
                    _ => {}
                },
            }
            let node = &mut self.doc.nodes[id];
            node.text_len = text_len;
            node.holds_cells = holds_cells;
            node.holds_blocks = holds_blocks;
            let parent = &mut self.doc.nodes[parent];
            parent.end = parent.end.max(end);
            parent.text_len += text_len;
            parent.holds_cells |= holds_cells;
            parent.holds_blocks |= holds_blocks;
        }
        self.doc
    }
}

// 3. 트리 구성 ----------------------------------------------------------------
pub(super) fn parse_document(source: &str) -> Document<'_> {
    let html = &source[..source.floor_char_boundary(u32::MAX as usize)];
    let bytes = html.as_bytes();
    let mut builder = TreeBuilder::new(html);
    let mut text_start = 0usize;
    let mut cursor = 0usize;

    while let Some(offset) = memchr::memchr(b'<', &bytes[cursor..]) {
        let lt = cursor + offset;
        let tail = &bytes[lt + 1..];

        // 1. 주석·doctype·처리 지시문
        if tail.starts_with(b"!") || tail.starts_with(b"?") {
            let is_comment = tail.starts_with(b"!--");
            let close = memchr::memchr_iter(b'>', tail).find(|&index| {
                let body = &tail[..index];
                !is_comment || body.ends_with(b"--") || (index > 4 && body.ends_with(b"--!"))
            });
            builder.append_text(text_start, lt);
            cursor = close.map_or(html.len(), |index| lt + index + 2);
            text_start = cursor;
            continue;
        }

        // 2. 태그 아닌 '<'
        let is_end_tag = tail.starts_with(b"/");
        let name_start = lt + 1 + usize::from(is_end_tag);
        if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
            cursor = lt + 1;
            continue;
        }
        builder.append_text(text_start, lt);
        let name_end = bytes[name_start..]
            .iter()
            .position(|byte| byte.is_ascii_whitespace() || matches!(byte, b'>' | b'/'))
            .map_or(html.len(), |index| name_start + index);
        let (tag, name) = builder.intern_tag(&html[name_start..name_end]);

        // 3. 끝 태그 (</br> 는 줄바꿈)
        if is_end_tag {
            if name == "br" {
                let first_attr = builder.doc.attrs.len() as u32;
                builder.append_node(NodeKind::Element { tag, first_attr });
            }
            builder.close_element(tag, &name);
            cursor = memchr::memchr(b'>', &bytes[name_end..])
                .map_or(html.len(), |index| name_end + index + 1);
            text_start = cursor;
            continue;
        }

        // 4. 시작 태그
        builder.close_implied(&name);
        let first_attr = builder.doc.attrs.len() as u32;
        let (tag_end, self_closing) = builder.read_attributes(name_end);
        let node = builder.append_node(NodeKind::Element { tag, first_attr });
        cursor = tag_end;
        text_start = tag_end;
        if self_closing || VOID_TAGS.contains(&name.as_ref()) {
            continue;
        }
        builder.open_element(node, tag, &name);

        // 5. 원문 텍스트 요소
        let shows_text = matches!(name.as_ref(), "textarea" | "title" | "xmp");
        if !shows_text && !matches!(name.as_ref(), "script" | "style") {
            continue;
        }
        let body = &bytes[tag_end..];
        let body_end = memchr::memchr_iter(b'<', body)
            .find(|&index| {
                let close = &body[index + 1..];
                close.first() == Some(&b'/')
                    && close
                        .get(1..=name.len())
                        .is_some_and(|window| window.eq_ignore_ascii_case(name.as_bytes()))
                    && !close
                        .get(name.len() + 1)
                        .is_some_and(u8::is_ascii_alphanumeric)
            })
            .map_or(html.len(), |index| tag_end + index);
        if shows_text {
            builder.append_text(tag_end, body_end);
        }
        builder.close_down_to(builder.stack.len() - 1);
        cursor = memchr::memchr(b'>', &bytes[body_end..])
            .map_or(html.len(), |index| body_end + index + 1);
        text_start = cursor;
    }
    builder.append_text(text_start, html.len());
    builder.finish_document()
}

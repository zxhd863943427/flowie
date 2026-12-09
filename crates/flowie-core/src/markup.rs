//! Inline markup inside a bullet's text. The stored text stays plain
//! markdown-lite; this parser splits it into runs for rendering.
//!
//! Supported: `**bold**`, `*italic*` / `_italic_`, `~~strike~~`, `` `code` ``,
//! `[label](url)` (`flowie:ID` urls link to other bullets), bare
//! `http(s)://` URLs, `#tag`, `@mention`, dates `2026-11-17`,
//! `==highlight==`, `{red}colored text{/}`, `$inline math$`,
//! `$$display math$$`, and `\` escapes for `$ * _ ` [ # = {`.

use std::ops::Range;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Text,
    /// Syntax characters (`**`, `[`, `](url)`, …): hidden when rendered, dimmed when editing.
    Marker,
    Code,
    /// Whole `$…$` / `$$…$$` span; `source` is the LaTeX inside.
    Math {
        source: Range<usize>,
        display: bool,
    },
    Link {
        url: String,
    },
    Tag,
    Mention,
    /// An ISO date (`2026-11-17`).
    Date,
}

/// Text colors usable as `{name}…{/}`.
pub const COLORS: [&str; 7] = ["red", "orange", "yellow", "green", "blue", "purple", "gray"];

#[derive(Debug, Clone, PartialEq)]
pub struct Run {
    pub range: Range<usize>,
    pub kind: Kind,
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub highlight: bool,
    /// Index into `COLORS`.
    pub color: Option<u8>,
}

/// The color after `current` when cycling: red, orange, …, gray, then none.
pub fn next_color(current: Option<u8>) -> Option<u8> {
    match current {
        None => Some(0),
        Some(i) if (i as usize) + 1 < COLORS.len() => Some(i + 1),
        Some(_) => None,
    }
}

/// Whether a run is a `{name}` or `{/}` color marker.
fn is_color_marker(s: &str, run: &Run) -> bool {
    run.kind == Kind::Marker && s[run.range.clone()].starts_with('{')
}

/// The pieces of `s` between color markers, each with its color. Plain text
/// is split at `cuts` so a range can recolor part of it; other runs (math,
/// links, code, …) stay whole.
fn color_atoms(s: &str, cuts: [usize; 2]) -> Vec<(Range<usize>, Option<u8>, bool)> {
    let mut out = Vec::new();
    for run in parse(s) {
        if is_color_marker(s, &run) {
            continue;
        }
        let content = run.kind != Kind::Marker;
        let mut start = run.range.start;
        if run.kind == Kind::Text {
            for cut in cuts {
                if cut > start && cut < run.range.end {
                    out.push((start..cut, run.color, content));
                    start = cut;
                }
            }
        }
        out.push((start..run.range.end, run.color, content));
    }
    out
}

fn overlaps(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.start < b.end && b.start < a.end
}

/// Colors of the text (not the markup) that `range` covers, in order.
pub fn colors_in(s: &str, range: Range<usize>) -> Vec<Option<u8>> {
    color_atoms(s, [range.start, range.end])
        .into_iter()
        .filter(|(r, _, content)| *content && overlaps(r, &range))
        .map(|(_, c, _)| c)
        .collect()
}

/// `s` with the text in `range` set to `color` (`None` removes it). Color
/// spans are rewritten around the range, so recoloring part of a colored
/// span splits it.
pub struct Recolored {
    pub text: String,
    /// Where the recolored text now is.
    pub range: Range<usize>,
    /// (old range, new start) of every piece that was kept.
    pieces: Vec<(Range<usize>, usize)>,
}

impl Recolored {
    /// Where an offset in the old text is in the new one.
    pub fn map(&self, old: usize) -> usize {
        for (r, new) in &self.pieces {
            if old <= r.end {
                return new + old.saturating_sub(r.start);
            }
        }
        self.text.len()
    }
}

pub fn recolor(s: &str, range: Range<usize>, color: Option<u8>) -> Recolored {
    let mut text = String::with_capacity(s.len() + 16);
    let mut pieces = Vec::new();
    let mut open: Option<u8> = None;
    let mut new_range: Option<Range<usize>> = None;
    for (r, old, _) in color_atoms(s, [range.start, range.end]) {
        let inside = overlaps(&r, &range);
        let c = if inside { color } else { old };
        if c != open {
            if open.is_some() {
                text.push_str("{/}");
            }
            if let Some(c) = c {
                text.push('{');
                text.push_str(COLORS[c as usize]);
                text.push('}');
            }
            open = c;
        }
        let start = text.len();
        text.push_str(&s[r.clone()]);
        if inside {
            let nr = new_range.get_or_insert(start..start);
            nr.end = text.len();
        }
        pieces.push((r, start));
    }
    if open.is_some() {
        text.push_str("{/}");
    }
    let range = new_range.unwrap_or(text.len()..text.len());
    Recolored { text, range, pieces }
}

/// A change to a bullet's text made by a format command: `range` of the old text becomes
/// `insert`, then `sel` (in the new text) is selected. Byte offsets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub range: Range<usize>,
    pub insert: String,
    pub sel: Range<usize>,
}

impl TextEdit {
    /// `s` with the edit made.
    pub fn apply(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len() + self.insert.len());
        out.push_str(&s[..self.range.start]);
        out.push_str(&self.insert);
        out.push_str(&s[self.range.end..]);
        out
    }
}

fn count_surrounding_byte(s: &str, sel: &Range<usize>, ch: u8) -> (usize, usize) {
    let left = s.as_bytes()[..sel.start].iter().rev().take_while(|&&b| b == ch).count();
    let right = s.as_bytes()[sel.end..].iter().take_while(|&&b| b == ch).count();
    (left, right)
}

fn repeated_byte(s: &str) -> Option<u8> {
    let bytes = s.as_bytes();
    let &first = bytes.first()?;
    bytes.iter().all(|&b| b == first).then_some(first)
}

/// Bold, italic, code, …: wrap the selection `sel` of `s` in `open`/`close`, the text staying
/// selected, or put the pair around the caret, the caret between them. A selection already
/// wrapped in the pair is unwrapped instead.
pub fn toggle_wrap(s: &str, sel: Range<usize>, open: &str, close: &str) -> TextEdit {
    if s.contains('`') || s.contains('$') {
        for span in parse_markup(s).spans {
            if sel.start > span.range.start && sel.end < span.range.end {
                let allow_unwrap = match &span.kind {
                    SpanKind::Code => {
                        let content = span.open.end..span.close.as_ref().map_or(span.range.end, |c| c.start);
                        open == "`" && close == "`" && sel == content
                    }
                    SpanKind::Math { source, display } => {
                        let delim = if *display { "$$" } else { "$" };
                        open == delim && close == delim && sel == *source
                    }
                    _ => continue,
                };
                if !allow_unwrap {
                    return TextEdit { range: sel.start..sel.start, insert: String::new(), sel };
                }
            }
        }
    }
    let inner = &s[sel.clone()];
    let should_unwrap = if inner.is_empty() {
        false
    } else if open == "*" && close == "*" {
        let (left, right) = count_surrounding_byte(s, &sel, b'*');
        left % 2 == 1 && right % 2 == 1
    } else if open == "**" && close == "**" {
        let (left, right) = count_surrounding_byte(s, &sel, b'*');
        left >= 2 && right >= 2
    } else if open == close {
        if let Some(ch) = repeated_byte(open) {
            let (left, right) = count_surrounding_byte(s, &sel, ch);
            left == open.len() && right == close.len()
        } else {
            sel.start >= open.len() && s[..sel.start].ends_with(open) && s[sel.end..].starts_with(close)
        }
    } else {
        sel.start >= open.len() && s[..sel.start].ends_with(open) && s[sel.end..].starts_with(close)
    };
    if should_unwrap {
        let outer = sel.start - open.len()..sel.end + close.len();
        let start = outer.start;
        return TextEdit { range: outer, insert: inner.to_string(), sel: start..start + inner.len() };
    }
    let start = sel.start + open.len();
    TextEdit { insert: format!("{open}{inner}{close}"), sel: start..start + inner.len(), range: sel }
}

/// Insert Link: the selection (or `link`) becomes the label of `[label](https://)`, the
/// address selected to be typed over.
pub fn insert_link(s: &str, sel: Range<usize>) -> TextEdit {
    let label = if sel.is_empty() { "link" } else { &s[sel.clone()] };
    let start = sel.start + label.len() + 3;
    TextEdit { insert: format!("[{label}](https://)"), sel: start..start + "https://".len(), range: sel }
}

pub fn is_tag_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-' || c == '/'
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric()
}

/// A stretch of inline markup whose syntax characters can be folded away while editing.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    /// The whole span, syntax included.
    pub range: Range<usize>,
    /// The opening syntax (`**`, `{red}`, `[`, the `\` of an escape, …).
    pub open: Range<usize>,
    /// The closing syntax (`**`, `{/}`, `](url)`, …); `None` for escapes and for
    /// a style whose closing marker was taken by other markup.
    pub close: Option<Range<usize>>,
    pub kind: SpanKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SpanKind {
    /// Bold, italic, strike, highlight or a color.
    Style,
    /// `\` plus the character it escapes.
    Escape,
    /// `` `code` ``.
    Code,
    /// `[label](url)`; `internal` when `url` is a valid `flowie:ID`.
    Link { label: Range<usize>, internal: bool },
    /// `$…$` or `$$…$$` formula.
    Math { source: Range<usize>, display: bool },
}

impl Span {
    /// The span's syntax characters.
    pub fn markers(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        std::iter::once(self.open.clone()).chain(self.close.clone())
    }

    /// Whether the span has nothing between its markers (`****`, `{red}{/}`).
    pub fn is_empty(&self) -> bool {
        self.markers().map(|m| m.len()).sum::<usize>() == self.range.len()
    }
}

/// Parsed inline markup: styled runs plus the foldable spans they form.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Markup {
    pub runs: Vec<Run>,
    /// In order of their closing marker.
    pub spans: Vec<Span>,
}

#[derive(Clone, Copy)]
enum Toggle {
    Bold,
    Italic,
    Strike,
    Highlight,
}

struct Parser<'a> {
    s: &'a str,
    runs: Vec<Run>,
    spans: Vec<Span>,
    bold: bool,
    italic: bool,
    strike: bool,
    highlight: bool,
    color: Option<u8>,
    /// Opening marker of each open toggle (by `Toggle`) and of the open color.
    opened: [Option<Range<usize>>; 5],
    text_start: usize,
}

impl<'a> Parser<'a> {
    fn flush(&mut self, upto: usize) {
        if upto > self.text_start {
            self.push(self.text_start..upto, Kind::Text);
        }
        self.text_start = upto;
    }

    fn push(&mut self, range: Range<usize>, kind: Kind) {
        if range.is_empty() {
            return;
        }
        // Merge adjacent plain text runs with identical style.
        if let Some(last) = self.runs.last_mut() {
            if last.kind == Kind::Text
                && kind == Kind::Text
                && last.range.end == range.start
                && (last.bold, last.italic, last.strike, last.highlight, last.color)
                    == (self.bold, self.italic, self.strike, self.highlight, self.color)
            {
                last.range.end = range.end;
                return;
            }
        }
        self.runs.push(Run {
            range,
            kind,
            bold: self.bold,
            italic: self.italic,
            strike: self.strike,
            highlight: self.highlight,
            color: self.color,
        });
    }

    fn emit(&mut self, at: usize, range: Range<usize>, kind: Kind) {
        self.flush(at);
        let end = range.end;
        self.push(range, kind);
        self.text_start = end;
    }

    fn flag(&mut self, t: Toggle) -> &mut bool {
        match t {
            Toggle::Bold => &mut self.bold,
            Toggle::Italic => &mut self.italic,
            Toggle::Strike => &mut self.strike,
            Toggle::Highlight => &mut self.highlight,
        }
    }

    fn emit_toggle(&mut self, at: usize, len: usize, t: Toggle) {
        let marker = at..at + len;
        if *self.flag(t) {
            self.flush(at);
            *self.flag(t) = false;
            self.emit(at, marker.clone(), Kind::Marker);
            self.close_span(t as usize, marker);
        } else {
            self.emit(at, marker.clone(), Kind::Marker);
            *self.flag(t) = true;
            self.opened[t as usize] = Some(marker);
        }
    }

    fn close_span(&mut self, slot: usize, close: Range<usize>) {
        if let Some(open) = self.opened[slot].take() {
            self.spans.push(Span { range: open.start..close.end, open, close: Some(close), kind: SpanKind::Style });
        }
    }

    /// Styles still open at the end (their closing marker went to other markup)
    /// run to the end of the text.
    fn finish(mut self) -> Markup {
        self.flush(self.s.len());
        let end = self.s.len();
        for open in self.opened.iter_mut().filter_map(Option::take) {
            self.spans.push(Span { range: open.start..end, open, close: None, kind: SpanKind::Style });
        }
        Markup { runs: self.runs, spans: self.spans }
    }

    fn prev_char(&self, i: usize) -> Option<char> {
        self.s[..i].chars().next_back()
    }
}

pub fn parse(s: &str) -> Vec<Run> {
    parse_markup(s).runs
}

/// Like `parse`, also pairing the syntax into foldable spans.
pub fn parse_markup(s: &str) -> Markup {
    const COLOR: usize = 4;
    let mut p = Parser {
        s,
        runs: Vec::new(),
        spans: Vec::new(),
        bold: false,
        italic: false,
        strike: false,
        highlight: false,
        color: None,
        opened: Default::default(),
        text_start: 0,
    };
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        let c = rest.chars().next().unwrap();
        // Escapes: hide the backslash, keep the next char literal.
        if c == '\\' {
            if let Some(n) = rest[1..].chars().next() {
                if "$*_`[]#@~\\={".contains(n) {
                    p.emit(i, i..i + 1, Kind::Marker);
                    let end = i + 1 + n.len_utf8();
                    p.spans.push(Span { range: i..end, open: i..i + 1, close: None, kind: SpanKind::Escape });
                    i = end;
                    continue;
                }
            }
        }
        // Display math $$…$$
        if let Some(after) = rest.strip_prefix("$$") {
            if let Some(end) = after.find("$$") {
                if end > 0 {
                    let src = i + 2..i + 2 + end;
                    let full = i..src.end + 2;
                    p.emit(i, full.clone(), Kind::Math { source: src.clone(), display: true });
                    p.spans.push(Span {
                        range: full,
                        open: i..i + 2,
                        close: Some(src.end..src.end + 2),
                        kind: SpanKind::Math { source: src, display: true },
                    });
                    i = i + 2 + end + 2;
                    continue;
                }
            }
        }
        // Inline math $…$ (pandoc rules: no space after opening / before closing,
        // closing not followed by a digit — so "$5 and $6" stays text).
        if c == '$' {
            if let Some(end) = find_inline_math_end(s, i) {
                let src = i + 1..end;
                let full = i..end + 1;
                p.emit(i, full.clone(), Kind::Math { source: src.clone(), display: false });
                p.spans.push(Span {
                    range: full,
                    open: i..i + 1,
                    close: Some(end..end + 1),
                    kind: SpanKind::Math { source: src, display: false },
                });
                i = end + 1;
                continue;
            }
        }
        if c == '`' {
            if let Some(end) = rest[1..].find('`') {
                if end > 0 {
                    let start = i;
                    p.emit(start, start..start + 1, Kind::Marker);
                    p.emit(start + 1, start + 1..start + 1 + end, Kind::Code);
                    p.emit(start + 1 + end, start + 1 + end..start + 2 + end, Kind::Marker);
                    p.spans.push(Span {
                        range: start..start + 2 + end,
                        open: start..start + 1,
                        close: Some(start + 1 + end..start + 2 + end),
                        kind: SpanKind::Code,
                    });
                    i = start + 2 + end;
                    continue;
                }
            }
        }
        if c == '[' {
            if let Some((label_end, url_end)) = find_link(rest) {
                let url = rest[label_end + 2..url_end].to_string();
                let internal = url.strip_prefix("flowie:").is_some_and(|id| id.parse::<crate::NodeId>().is_ok());
                p.emit(i, i..i + 1, Kind::Marker);
                p.emit(i + 1, i + 1..i + label_end, Kind::Link { url });
                p.emit(i + label_end, i + label_end..i + url_end + 1, Kind::Marker);
                p.spans.push(Span {
                    range: i..i + url_end + 1,
                    open: i..i + 1,
                    close: Some(i + label_end..i + url_end + 1),
                    kind: SpanKind::Link { label: i + 1..i + label_end, internal },
                });
                i += url_end + 1;
                continue;
            }
        }
        if (rest.starts_with("http://") || rest.starts_with("https://")) && p.prev_char(i).is_none_or(|c| !is_word_char(c)) {
            let len = rest.find(|c: char| c.is_whitespace() || "<>\"".contains(c)).unwrap_or(rest.len());
            let mut len = len;
            while len > 0 && ".,;:!?)".contains(rest[..len].chars().next_back().unwrap()) {
                len -= 1;
            }
            let url = rest[..len].to_string();
            p.emit(i, i..i + len, Kind::Link { url });
            i += len;
            continue;
        }
        if (c == '#' || c == '@') && p.prev_char(i).is_none_or(|c| c.is_whitespace() || "([{\"'".contains(c)) {
            let body = rest[1..].find(|c: char| !is_tag_char(c)).unwrap_or(rest.len() - 1);
            if body > 0 {
                let kind = if c == '#' { Kind::Tag } else { Kind::Mention };
                p.emit(i, i..i + 1 + body, kind);
                i += 1 + body;
                continue;
            }
        }
        if rest.starts_with("==") && (p.highlight || rest[2..].contains("==")) {
            p.emit_toggle(i, 2, Toggle::Highlight);
            i += 2;
            continue;
        }
        if c == '{' {
            if p.color.is_some() && rest.starts_with("{/}") {
                p.flush(i);
                p.color = None;
                p.emit(i, i..i + 3, Kind::Marker);
                p.close_span(COLOR, i..i + 3);
                i += 3;
                continue;
            }
            if p.color.is_none() {
                if let Some(close) = rest.find('}') {
                    let name = &rest[1..close];
                    if let Some(ix) = COLORS.iter().position(|c| *c == name) {
                        if rest[close..].contains("{/}") {
                            p.emit(i, i..i + close + 1, Kind::Marker);
                            p.color = Some(ix as u8);
                            p.opened[COLOR] = Some(i..i + close + 1);
                            i += close + 1;
                            continue;
                        }
                    }
                }
            }
        }
        if c.is_ascii_digit() && p.prev_char(i).is_none_or(|ch| !ch.is_alphanumeric()) {
            if let Some(len) = date_len(rest) {
                p.emit(i, i..i + len, Kind::Date);
                i += len;
                continue;
            }
        }
        if p.bold
            && p.italic
            && rest.starts_with("***")
            && p.opened[Toggle::Italic as usize]
                .as_ref()
                .zip(p.opened[Toggle::Bold as usize].as_ref())
                .is_some_and(|(it, bd)| it.start > bd.start)
        {
            p.emit_toggle(i, 1, Toggle::Italic);
            i += 1;
            continue;
        }
        if rest.starts_with("**") && (p.bold || rest[2..].contains("**")) {
            p.emit_toggle(i, 2, Toggle::Bold);
            i += 2;
            continue;
        }
        if rest.starts_with("~~") && (p.strike || rest[2..].contains("~~")) {
            p.emit_toggle(i, 2, Toggle::Strike);
            i += 2;
            continue;
        }
        if c == '*' || c == '_' {
            let prev = p.prev_char(i);
            let next = rest[1..].chars().next();
            // `**` or `__` that isn't bold yet (still being typed) is not an empty italic.
            let can_open = !p.italic
                && next.is_some_and(|n| !n.is_whitespace() && n != c)
                && (c == '*' || prev.is_none_or(|ch| !is_word_char(ch)))
                && rest[1..].contains(c);
            let can_close = p.italic && prev.is_some_and(|ch| !ch.is_whitespace()) && (c == '*' || next.is_none_or(|ch| !is_word_char(ch)));
            if can_open || can_close {
                p.emit_toggle(i, 1, Toggle::Italic);
                i += 1;
                continue;
            }
        }
        i += c.len_utf8();
    }
    p.finish()
}

/// Length of a valid Gregorian ISO date (`YYYY-MM-DD`) at the start of `s`, if any.
pub fn date_len(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() < 10 {
        return None;
    }
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    if !(digits(0..4) && b[4] == b'-' && digits(5..7) && b[7] == b'-' && digits(8..10)) {
        return None;
    }
    if b.get(10).is_some_and(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let year: u32 = s[0..4].parse().ok()?;
    let month: u32 = s[5..7].parse().ok()?;
    let day: u32 = s[8..10].parse().ok()?;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
            if leap {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    (1..=max_day).contains(&day).then_some(10)
}

/// Whether `s` holds the shape of an ISO date (`DDDD-DD-DD`, digits) anywhere: a cheap test
/// before parsing it, since a dash alone is common in English text (a third of the bullets
/// in an English Wikipedia outline).
pub fn has_date_shape(s: &str) -> bool {
    let b = s.as_bytes();
    let digits = |r: std::ops::Range<usize>| b[r].iter().all(u8::is_ascii_digit);
    // `d` is the first dash of `YYYY-MM-DD`, so 4 <= d and d + 6 <= len.
    let mut from = 4;
    while from + 6 <= b.len() {
        let Some(rel) = memchr::memchr(b'-', &b[from..b.len() - 5]) else { return false };
        let d = from + rel;
        if b[d + 3] == b'-' && digits(d - 4..d) && digits(d + 1..d + 3) && digits(d + 4..d + 6) {
            return true;
        }
        from = d + 1;
    }
    false
}

/// All ISO dates in `s`.
pub fn dates(s: &str) -> Vec<&str> {
    if !has_date_shape(s) {
        return Vec::new();
    }
    parse(s).into_iter().filter(|r| r.kind == Kind::Date).map(|r| &s[r.range]).collect()
}

fn is_cjk_or_fullwidth_punct(c: char) -> bool {
    matches!(
        c,
        '\u{3000}'..='\u{303F}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{20000}'..='\u{2FA1F}'
    )
}

fn find_inline_math_end(s: &str, open: usize) -> Option<usize> {
    let after = s[open + 1..].chars().next()?;
    if after.is_whitespace() || after == '$' {
        return None;
    }
    if after.is_ascii_digit() {
        let mut k = open + 1;
        let bytes = s.as_bytes();
        while k < bytes.len() {
            if bytes[k].is_ascii_digit() {
                k += 1;
            } else if matches!(bytes[k], b'.' | b',') && bytes.get(k + 1).is_some_and(u8::is_ascii_digit) {
                k += 2;
            } else {
                break;
            }
        }
        if s[k..].chars().next().is_some_and(is_cjk_or_fullwidth_punct) {
            return None;
        }
    }
    let mut j = open + 1;
    while j < s.len() {
        let rest = &s[j..];
        let c = rest.chars().next()?;
        if c == '\\' {
            j += 1 + rest[1..].chars().next().map_or(0, char::len_utf8);
            continue;
        }
        if c == '$' {
            let before = s[..j].chars().next_back()?;
            let next = rest[1..].chars().next();
            return (!before.is_whitespace() && next.is_none_or(|n| !n.is_ascii_digit())).then_some(j);
        }
        j += c.len_utf8();
    }
    None
}

/// For `[label](url)` at the start of `s`: (index of `]`, index of `)`).
fn find_link(s: &str) -> Option<(usize, usize)> {
    let close = s.find(']')?;
    if close < 2 || !s[close..].starts_with("](") {
        return None;
    }
    let url_end = close + 2 + s[close + 2..].find(')')?;
    if url_end == close + 2 || s[close + 2..url_end].contains(char::is_whitespace) {
        return None;
    }
    Some((close, url_end))
}

/// If `text` (trimmed) is an inline embedded query `{{query ...}}`, return the inner query
/// expression (trimmed). Matching on `query` is ASCII case-insensitive.
pub fn parse_inline_query(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let inner = trimmed.strip_prefix("{{")?.strip_suffix("}}")?;
    if inner.contains("{{") || inner.contains("}}") {
        return None;
    }
    let prefix = inner.get(..5)?;
    if !prefix.eq_ignore_ascii_case("query") {
        return None;
    }
    let rest = &inner[5..];
    if rest.is_empty() {
        return Some("");
    }
    rest.chars().next()?.is_whitespace().then(|| rest.trim())
}

/// Text with markers removed, e.g. for window titles and breadcrumbs.
pub fn plain_text(s: &str) -> String {
    plain_text_cow(s).into_owned()
}

/// Borrow marker-free labels for callers that only compare them. Tags, dates, bare links
/// and math retain their original text in `plain_text`.
pub fn plain_text_cow(s: &str) -> std::borrow::Cow<'_, str> {
    if s.bytes().any(|b| matches!(b, b'\\' | b'`' | b'[' | b'*' | b'_' | b'~' | b'=' | b'{')) {
        std::borrow::Cow::Owned(parse(s).into_iter().filter(|r| r.kind != Kind::Marker).map(|r| &s[r.range]).collect())
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Marker-free plain text for `range` inside `full`, parsing `full` once so even partial
/// selections inside `**bold**`, `{red}text{/}` or `[label](url)` strip enclosing markers.
/// Leaves `code` blocks verbatim.
pub fn plain_text_range(full: &str, range: Range<usize>, code: bool) -> String {
    let start = full.floor_char_boundary(range.start.min(full.len()));
    let end = full.floor_char_boundary(range.end.min(full.len())).max(start);
    if start >= end {
        return String::new();
    }
    if code || !full.bytes().any(|b| matches!(b, b'\\' | b'`' | b'[' | b'*' | b'_' | b'~' | b'=' | b'{')) {
        return full[start..end].to_string();
    }
    let mut out = String::with_capacity(end - start);
    for run in parse(full) {
        if run.kind == Kind::Marker {
            continue;
        }
        let s = run.range.start.max(start);
        let e = run.range.end.min(end);
        if s < e {
            out.push_str(&full[s..e]);
        }
    }
    out
}

/// What `rewrite_links` does with one `[label](url)` link.
pub enum LinkEdit {
    Keep,
    /// Replace the link with its label (markup inside the label stays).
    Unlink,
    /// Point it somewhere else.
    Url(String),
}

/// `s` with each `[label](url)` link passed through `f` (bare web addresses
/// are left alone).
pub fn rewrite_links(s: &str, mut f: impl FnMut(&str) -> LinkEdit) -> String {
    if !s.contains("](") {
        return s.to_string();
    }
    let runs = parse(s);
    let mut out = String::with_capacity(s.len());
    let mut copied = 0;
    for (k, run) in runs.iter().enumerate() {
        let Kind::Link { url } = &run.kind else { continue };
        // `[` marker, the label, then the `](url)` marker.
        let open = run.range.start.checked_sub(1).filter(|&o| k > 0 && runs[k - 1].range == (o..run.range.start));
        let close =
            runs.get(k + 1).filter(|r| r.kind == Kind::Marker && r.range.start == run.range.end && s[r.range.clone()].starts_with("]("));
        let (Some(open), Some(close)) = (open, close) else { continue };
        match f(url) {
            LinkEdit::Keep => continue,
            LinkEdit::Unlink => {
                out.push_str(&s[copied..open]);
                out.push_str(&s[run.range.clone()]);
            }
            LinkEdit::Url(new) => {
                out.push_str(&s[copied..open]);
                out.push('[');
                out.push_str(&s[run.range.clone()]);
                out.push_str("](");
                out.push_str(&new);
                out.push(')');
            }
        }
        copied = close.range.end;
    }
    out.push_str(&s[copied..]);
    out
}

/// Rewrite the display label of any `[label](target_url)` link in `s` for which `f(label)`
/// returns `Some(new_label)`. Returns `None` when nothing in `s` changed.
pub fn rewrite_link_labels(s: &str, target_url: &str, mut f: impl FnMut(&str) -> Option<String>) -> Option<String> {
    if !s.contains(target_url) {
        return None;
    }
    let runs = parse(s);
    let mut out: Option<String> = None;
    let mut copied = 0;
    for (k, run) in runs.iter().enumerate() {
        let Kind::Link { url } = &run.kind else { continue };
        if url != target_url {
            continue;
        }
        let open = run.range.start.checked_sub(1).filter(|&o| k > 0 && runs[k - 1].range == (o..run.range.start));
        let close =
            runs.get(k + 1).filter(|r| r.kind == Kind::Marker && r.range.start == run.range.end && s[r.range.clone()].starts_with("]("));
        let (Some(open), Some(close)) = (open, close) else { continue };
        let label = &s[run.range.clone()];
        let Some(new_label) = f(label) else { continue };
        if new_label == label {
            continue;
        }
        let buf = out.get_or_insert_with(|| String::with_capacity(s.len() + 16));
        buf.push_str(&s[copied..open]);
        buf.push('[');
        buf.push_str(&new_label);
        buf.push_str(&s[close.range.clone()]);
        copied = close.range.end;
    }
    if let Some(mut buf) = out {
        buf.push_str(&s[copied..]);
        Some(buf)
    } else {
        None
    }
}

/// Return both `(concept_stem_label, full_first_line_label)` derived from raw bullet markup text.
pub fn default_link_labels_for_text(raw: &str) -> (String, String) {
    let plain = plain_text(raw);
    let stem = default_link_label(&plain);
    let first_line = plain.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut full = String::with_capacity(first_line.len());
    let mut prev_space = true;
    for c in first_line.chars() {
        if c == '[' || c == ']' {
            continue;
        }
        if c.is_whitespace() {
            if !prev_space {
                full.push(' ');
                prev_space = true;
            }
        } else {
            full.push(c);
            prev_space = false;
        }
    }
    while full.ends_with(' ') {
        full.pop();
    }
    (stem, full)
}

const MAX_DEFAULT_LINK_LABEL_CHARS: usize = 36;
const CONCEPT_STEM_SEPARATORS: [&str; 5] = ["：", ": ", " — ", "——", " - "];

/// Derive a concise, readable link display label from a bullet's plain text.
/// Strips brackets, collapses whitespace on the first non-blank line, extracts a
/// 2–28 character concept stem before a definition separator (`：`, `: `, ` — `, `——`, ` - `)
/// when present, and otherwise truncates cleanly at punctuation or word boundaries.
pub fn default_link_label(plain: &str) -> String {
    let first_line = plain.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    let mut cleaned = String::with_capacity(first_line.len());
    let mut prev_space = true;
    for c in first_line.chars() {
        if c == '[' || c == ']' {
            continue;
        }
        if c.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(c);
            prev_space = false;
        }
    }
    while cleaned.ends_with(' ') {
        cleaned.pop();
    }
    if cleaned.is_empty() {
        return String::new();
    }

    let mut best_pos = usize::MAX;
    let mut best_stem: Option<&str> = None;
    for sep in CONCEPT_STEM_SEPARATORS {
        if let Some(pos) = cleaned.find(sep) {
            if pos < best_pos {
                let prefix = cleaned[..pos].trim();
                let chars = prefix.chars().count();
                if (2..=28).contains(&chars) && prefix.chars().any(char::is_alphanumeric) {
                    best_pos = pos;
                    best_stem = Some(prefix);
                }
            }
        }
    }
    if let Some(stem) = best_stem {
        return stem.to_string();
    }

    if cleaned.chars().count() <= MAX_DEFAULT_LINK_LABEL_CHARS {
        return cleaned;
    }

    let limit_byte = cleaned.char_indices().nth(MAX_DEFAULT_LINK_LABEL_CHARS).map_or(cleaned.len(), |(b, _)| b);
    let head = &cleaned[..limit_byte];
    let mut cut_byte = None;
    for (idx, (b, c)) in head.char_indices().enumerate() {
        if idx >= 14 {
            if matches!(c, ' ' | '，' | '。' | '；' | '、' | '！' | '？') {
                cut_byte = Some(b);
            } else if matches!(c, '）' | ')') {
                cut_byte = Some(b + c.len_utf8());
            }
        }
    }
    let slice = if let Some(b) = cut_byte {
        head[..b].trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '，' | '。' | '；' | '、' | '！' | '？'))
    } else {
        let fallback_byte = cleaned.char_indices().nth(32).map_or(cleaned.len(), |(b, _)| b);
        cleaned[..fallback_byte].trim_end()
    };
    if slice.is_empty() {
        let fallback: String = cleaned.chars().take(32).collect();
        format!("{fallback}…")
    } else {
        format!("{slice}…")
    }
}

/// Supported two-bracket internal link completion triggers (ASCII, Chinese fullwidth, and mixed IME pairs).
pub const LINK_OPEN_TRIGGERS: [&str; 4] = ["[[", "【【", "[【", "【["];

/// Whether `c` closes a link trigger (`]` or `】`).
pub fn is_link_close_bracket(c: char) -> bool {
    matches!(c, ']' | '】')
}

/// Find the rightmost active link trigger before the caret on a single line.
/// Returns `(byte_start_in_line, trigger_byte_len, query_byte_len)`.
pub fn rfind_link_trigger(line_before_caret: &str) -> Option<(usize, usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for trig in LINK_OPEN_TRIGGERS {
        if let Some(rel) = line_before_caret.rfind(trig) {
            if best.is_none_or(|(b, _)| rel > b) {
                best = Some((rel, trig.len()));
            }
        }
    }
    let (rel, trig_len) = best?;
    let query = &line_before_caret[rel + trig_len..];
    if matches!(query, "】" | "】】") {
        return Some((rel, trig_len, 0));
    }
    (!query.chars().any(is_link_close_bracket)).then_some((rel, trig_len, query.len()))
}

/// Byte length of up to two immediately adjacent closing brackets (`]` or `】`) after the caret.
pub fn link_trigger_close_bytes(after_caret: &str) -> usize {
    after_caret.chars().take(2).take_while(|&c| is_link_close_bracket(c)).map(char::len_utf8).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_shape_is_found_wherever_a_date_could_be() {
        for yes in ["2026-12-08", "on 2026-12-08", "2026-12-08 then", "a-b 2026-12-08", "日期 2026-02-30 无效也算形状", "--2026-12-08"]
        {
            assert!(has_date_shape(yes), "{yes}");
        }
        for no in ["", "2026-12-0", "well-known", "2026/12/08", "20261-2-08", "x-2026-1-08", "a 2026-12-0b", "一-二-三四五六七八九"]
        {
            assert!(!has_date_shape(no), "{no}");
        }
        // The shape alone is what's tested; the parser still checks the calendar.
        assert!(dates("due 2026-02-30").is_empty());
        assert_eq!(dates("well-known, due 2026-12-08."), ["2026-12-08"]);
    }

    #[test]
    fn parse_inline_query_extracts_trimmed_expr_and_rejects_non_queries() {
        assert_eq!(parse_inline_query("{{query is:todo is:open}}"), Some("is:todo is:open"));
        assert_eq!(parse_inline_query("  {{QUERY   #work -done }}  "), Some("#work -done"));
        assert_eq!(parse_inline_query("{{query}}"), Some(""));
        assert_eq!(parse_inline_query("{{query   }}"), Some(""));
        assert_eq!(parse_inline_query("{{queryfoo}}"), None);
        assert_eq!(parse_inline_query("prefix {{query #work}}"), None);
        assert_eq!(parse_inline_query("{{query #a}} {{query #b}}"), None);
        assert_eq!(parse_inline_query("{{date}}"), None);
        assert_eq!(parse_inline_query("plain text"), None);
    }
}

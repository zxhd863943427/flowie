//! Search queries: every whitespace-separated term must match (AND).
//! Terms: plain words (substring, case-insensitive, in text or note),
//! `"quoted phrases"`, `#tag` / `@mention` (whole-token), `-term` (exclude),
//! `is:done` / `is:open`, `is:todo` / `is:heading` / `is:quote` / `is:code`,
//! `has:note`, `has:image`, `is:new` (imported roots not looked at yet), `changed:7d` (also `h`, `m`, `w`), and date filters over the
//! dates written in bullets: `date:2026-11`, `date:today`, `before:2026-12-01`,
//! `after:today`.

use crate::tree::{BlockKind, Node};

#[derive(Debug, Clone, PartialEq)]
enum Term {
    Text(String),
    Tag(String),
    Done(bool),
    Kinds(Vec<BlockKind>),
    HasNote,
    HasImage,
    /// An imported root not seen yet (see `Query::set_new`).
    New,
    /// Modified within this many milliseconds.
    Changed(i64),
    DatePrefix(String),
    Before(String),
    After(String),
}

/// Today's local date as `YYYY-MM-DD`.
pub fn today() -> String {
    chrono::Local::now().format("%Y-%m-%d").to_string()
}

fn resolve_date(s: &str) -> String {
    use chrono::{Duration, Local};
    match s {
        "today" => today(),
        "tomorrow" => (Local::now() + Duration::days(1)).format("%Y-%m-%d").to_string(),
        "yesterday" => (Local::now() - Duration::days(1)).format("%Y-%m-%d").to_string(),
        _ => s.to_string(),
    }
}

fn parse_span(s: &str) -> Option<i64> {
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = num.parse().ok()?;
    let ms = match unit {
        "m" | "min" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        "w" => 7 * 86_400_000,
        _ => return None,
    };
    Some(n * ms)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Query {
    terms: Vec<(bool, Term)>, // (negated, term)
    raw: String,
    /// What `is:new` matches: the tree doesn't know which roots are unread.
    new: std::collections::HashSet<crate::tree::NodeId>,
}

impl Query {
    pub fn parse(input: &str) -> Query {
        let mut terms = Vec::new();
        let mut chars = input.trim().chars().peekable();
        while chars.peek().is_some() {
            while chars.peek().is_some_and(|c| c.is_whitespace()) {
                chars.next();
            }
            let mut neg = false;
            if chars.peek() == Some(&'-') {
                neg = true;
                chars.next();
            }
            let mut word = String::new();
            if chars.peek() == Some(&'"') {
                chars.next();
                for c in chars.by_ref() {
                    if c == '"' {
                        break;
                    }
                    word.push(c);
                }
            } else {
                while let Some(&c) = chars.peek() {
                    if c.is_whitespace() {
                        break;
                    }
                    word.push(c);
                    chars.next();
                }
            }
            if word.is_empty() {
                continue;
            }
            let lower = fold(&word);
            let term = match lower.as_str() {
                "is:done" | "is:completed" => Term::Done(true),
                "is:open" | "is:undone" => Term::Done(false),
                "is:todo" => Term::Kinds(vec![BlockKind::Todo]),
                "is:heading" => Term::Kinds(vec![BlockKind::H1, BlockKind::H2, BlockKind::H3]),
                "is:quote" => Term::Kinds(vec![BlockKind::Quote]),
                "is:code" => Term::Kinds(vec![BlockKind::Code]),
                "is:paragraph" => Term::Kinds(vec![BlockKind::Paragraph]),
                "has:note" => Term::HasNote,
                "has:image" | "is:image" => Term::HasImage,
                "is:new" => Term::New,
                _ if lower.starts_with("changed:") && parse_span(&lower[8..]).is_some() => Term::Changed(parse_span(&lower[8..]).unwrap()),
                _ if lower.starts_with("date:") && lower.len() > 5 => Term::DatePrefix(resolve_date(&lower[5..])),
                _ if lower.starts_with("before:") && lower.len() > 7 => Term::Before(resolve_date(&lower[7..])),
                _ if lower.starts_with("after:") && lower.len() > 6 => Term::After(resolve_date(&lower[6..])),
                _ if (lower.starts_with('#') || lower.starts_with('@')) && lower.chars().count() > 1 => Term::Tag(lower),
                _ => Term::Text(lower),
            };
            terms.push((neg, term));
        }
        Query { terms, raw: input.to_string(), new: Default::default() }
    }

    /// The bullets `is:new` matches.
    pub fn set_new(&mut self, ids: std::collections::HashSet<crate::tree::NodeId>) {
        self.new = ids;
    }

    pub fn is_empty(&self) -> bool {
        self.terms.is_empty()
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Lowercased plain terms, for highlighting matches.
    pub fn highlight_terms(&self) -> Vec<String> {
        self.terms
            .iter()
            .filter(|(neg, _)| !neg)
            .filter_map(|(_, t)| match t {
                Term::Text(s) | Term::Tag(s) => Some(s.clone()),
                Term::DatePrefix(d) => Some(d.clone()),
                _ => None,
            })
            .collect()
    }

    pub fn matches(&self, node: &Node) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        let now = if self.terms.iter().any(|(_, t)| matches!(t, Term::Changed(_))) { crate::tree::now_millis() } else { 0 };
        self.matches_at(node, now)
    }

    /// Same as [`Query::matches`], with caller-supplied timestamp `now` (avoids per-node clock reads).
    pub fn matches_at(&self, node: &Node, now: i64) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        // Pass 1: evaluate cheap metadata / boolean terms first to avoid scanning text on misses.
        for (neg, term) in &self.terms {
            let hit = match term {
                Term::Done(d) => node.completed == *d,
                Term::Kinds(k) => k.contains(&node.kind),
                Term::HasNote => !node.note.trim().is_empty(),
                Term::HasImage => !node.image.is_empty(),
                Term::New => self.new.contains(&node.id),
                Term::Changed(ms) => now - node.modified <= *ms,
                _ => continue,
            };
            if hit == *neg {
                return false;
            }
        }
        // Pass 2: evaluate text, tag, and date terms.
        let mut folded_text: Option<String> = None;
        let mut folded_note: Option<String> = None;
        let mut cached_dates: Option<Vec<&str>> = None;
        for (neg, term) in &self.terms {
            let hit = match term {
                Term::Text(s) => {
                    contains_ignore_case_with(&node.text, s, &mut folded_text)
                        || (!node.note.is_empty() && contains_ignore_case_with(&node.note, s, &mut folded_note))
                }
                Term::Tag(tag) => {
                    let t = folded_text.get_or_insert_with(|| fold(&node.text));
                    if has_tag(t, tag) {
                        true
                    } else if !node.note.is_empty() {
                        let n = folded_note.get_or_insert_with(|| fold(&node.note));
                        has_tag(n, tag)
                    } else {
                        false
                    }
                }
                Term::DatePrefix(p) => {
                    let dates = cached_dates.get_or_insert_with(|| crate::markup::dates(&node.text));
                    dates.iter().any(|d| d.starts_with(p.as_str()))
                }
                Term::Before(b) => {
                    let dates = cached_dates.get_or_insert_with(|| crate::markup::dates(&node.text));
                    dates.iter().any(|d| *d < b.as_str())
                }
                Term::After(a) => {
                    let dates = cached_dates.get_or_insert_with(|| crate::markup::dates(&node.text));
                    dates.iter().any(|d| *d > a.as_str())
                }
                Term::Done(_) | Term::Kinds(_) | Term::HasNote | Term::HasImage | Term::New | Term::Changed(_) => continue,
            };
            if hit == *neg {
                return false;
            }
        }
        true
    }

    /// These filters can change membership beyond the node being edited.
    pub fn depends_on_search_context(&self) -> bool {
        self.terms.iter().any(|(_, term)| matches!(term, Term::New | Term::Changed(_)))
    }
}

/// Zero-allocation case-insensitive substring check when `haystack` & `needle_lower`
/// only contain ASCII and/or CJK `U+3000..=U+9FFF` characters.
#[inline]
pub fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    let mut scratch = None;
    contains_ignore_case_with(haystack, needle_lower, &mut scratch)
}

#[inline]
fn contains_ignore_case_with(haystack: &str, needle_lower: &str, folded_cache: &mut Option<String>) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        return ascii_contains_ignore_case(haystack.as_bytes(), needle_lower.as_bytes());
    }
    // If `needle_lower` contains only caseless characters (CJK ideographs/kana/symbols U+3000..=U+9FFF
    // and non-letter ASCII), no uppercase character in `haystack` can fold into `needle_lower`.
    let needle_caseless = needle_lower.chars().all(|c| (c.is_ascii() && !c.is_ascii_lowercase()) || ('\u{3000}'..='\u{9FFF}').contains(&c));
    if needle_caseless {
        return haystack.contains(needle_lower);
    }
    // If `needle_lower` has only ASCII + CJK and `haystack` has no uppercase ASCII (and no non-ASCII
    // characters outside caseless CJK/punctuation blocks), `haystack.contains(needle_lower)` is exact.
    let is_caseless_non_ascii = |c: char| matches!(c as u32, 0x2000..=0x206F | 0x3000..=0x9FFF | 0xFF00..=0xFFEF);
    if needle_lower.chars().all(|c| c.is_ascii() || is_caseless_non_ascii(c))
        && haystack.chars().all(|c| (c.is_ascii() && !c.is_ascii_uppercase()) || is_caseless_non_ascii(c))
    {
        return haystack.contains(needle_lower);
    }
    let folded = folded_cache.get_or_insert_with(|| fold(haystack));
    folded.contains(needle_lower)
}

#[inline]
fn ascii_contains_ignore_case(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.len() > haystack.len() {
        return false;
    }
    let first = needle_lower[0];
    let limit = haystack.len() - needle_lower.len();
    let mut i = 0;
    while i <= limit {
        if haystack[i].to_ascii_lowercase() == first && haystack[i..i + needle_lower.len()].eq_ignore_ascii_case(needle_lower) {
            return true;
        }
        i += 1;
    }
    false
}

/// Case folding for matching (lowercase; good enough for CJK, which has no case).
pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

fn has_tag(haystack: &str, tag: &str) -> bool {
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(tag) {
        let begin = start + pos;
        let end = begin + tag.len();
        let before_ok = haystack[..begin].chars().next_back().is_none_or(|c| !crate::markup::is_tag_char(c));
        let after_ok = haystack[end..].chars().next().is_none_or(|c| !crate::markup::is_tag_char(c));
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Byte ranges of `terms` inside `text` (case-insensitive), sorted, non-overlapping.
pub fn find_highlights(text: &str, terms: &[String]) -> Vec<std::ops::Range<usize>> {
    let mut out: Vec<std::ops::Range<usize>> = Vec::new();
    if terms.is_empty() {
        return out;
    }
    // Lowercasing may change byte lengths for some scripts; map via char boundaries.
    let lower = fold(text);
    if lower.len() != text.len() {
        return out;
    }
    for term in terms {
        let mut start = 0;
        while let Some(pos) = lower[start..].find(term.as_str()) {
            let s = start + pos;
            out.push(s..s + term.len());
            start = s + term.len().max(1);
        }
    }
    out.sort_by_key(|r| r.start);
    let mut merged: Vec<std::ops::Range<usize>> = Vec::new();
    for r in out {
        if let Some(last) = merged.last_mut() {
            if r.start <= last.end {
                last.end = last.end.max(r.end);
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

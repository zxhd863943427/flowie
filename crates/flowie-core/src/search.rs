//! Search queries: every whitespace-separated term must match (AND).
//! Terms: plain words (substring, case-insensitive, in text or note),
//! `"quoted phrases"`, `#tag` / `@mention` (whole-token), `-term` (exclude),
//! `is:done` / `is:open`, `is:todo` / `is:heading` / `is:quote` / `is:code`,
//! `has:note`, `has:image`, `is:template`, `is:new` (imported roots not looked at yet), `changed:7d` (also `h`, `m`, `w`), and date filters over the
//! dates written in bullets: `date:2026-11`, `date:today`, `before:2026-12-01`,
//! `after:today`.

use crate::tree::{BlockKind, Node, NodeIdSet};

mod cursor;
pub use cursor::OutlineCursor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MatchMode {
    /// Exact UTF-8 bytes: every scalar is caseless and no other Unicode scalar lowercases to it.
    Caseless,
    /// Lowercase ASCII needle; `has_trailing_i` guards U+0130 (`İ`, which folds to `"i\u{0307}"`
    /// and can only match an ASCII needle when `'i'` is the final byte) and `has_k` guards U+212A (`K`).
    Ascii { has_trailing_i: bool, has_k: bool },
    /// General lowercased Unicode needle.
    Unicode,
}

/// Whether `c` is caseless and no other Unicode scalar lowercases into it.
#[inline]
pub fn is_caseless_char(c: char) -> bool {
    (c.is_ascii() && !c.is_ascii_alphabetic())
        || ('\u{3040}'..='\u{30FF}').contains(&c)
        || ('\u{3400}'..='\u{4DBF}').contains(&c)
        || ('\u{4E00}'..='\u{9FFF}').contains(&c)
        || ('\u{AC00}'..='\u{D7AF}').contains(&c)
        || ('\u{20000}'..='\u{2FA1F}').contains(&c)
}

/// SIMD check for whether `haystack` contains either `b1` or `b2`.
#[inline]
pub fn contains_any_byte2(haystack: &[u8], b1: u8, b2: u8) -> bool {
    memchr::memchr2(b1, b2, haystack).is_some()
}

/// Approximate relative frequency rank for lowercase ASCII bytes (lower = rarer),
/// used to pick the best SIMD prefilter byte in [`contains_ascii_ci`].
#[inline]
const fn ascii_byte_rank(b: u8) -> u8 {
    match b {
        b' ' => 255,
        b'e' => 240,
        b't' => 220,
        b'a' => 215,
        b'o' => 210,
        b'i' => 205,
        b'n' => 200,
        b's' => 195,
        b'r' => 190,
        b'h' => 180,
        b'l' => 170,
        b'd' => 165,
        b'c' => 160,
        b'u' => 155,
        b'm' => 150,
        b'f' => 140,
        b'p' => 135,
        b'g' => 130,
        b'w' => 125,
        b'y' => 120,
        b'b' => 115,
        b'v' => 100,
        b'k' => 90,
        b'0'..=b'9' => 80,
        b'x' => 70,
        b'j' => 65,
        b'q' => 60,
        b'z' => 55,
        b'.' | b',' | b'-' | b'/' | b':' => 50,
        _ => 30,
    }
}

#[inline]
fn pick_rarest_ascii_idx(needle_lower: &[u8]) -> usize {
    let mut best_idx = 0;
    let mut best_rank = u8::MAX;
    for (i, &b) in needle_lower.iter().enumerate() {
        let rank = ascii_byte_rank(b);
        if rank < best_rank {
            best_rank = rank;
            best_idx = i;
        }
    }
    best_idx
}

#[inline]
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    memchr::memmem::find(haystack, needle).is_some()
}

/// SIMD check for U+0130 (`İ`, UTF-8 `[0xC4, 0xB0]`).
#[inline]
fn contains_dotted_i(hay: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(rel) = memchr::memchr(0xC4, &hay[offset..]) {
        let pos = offset + rel;
        if hay.get(pos + 1) == Some(&0xB0) {
            return true;
        }
        offset = pos + 1;
    }
    false
}

/// SIMD check for U+212A (`K`, UTF-8 `[0xE2, 0x84, 0xAA]`).
#[inline]
fn contains_kelvin(hay: &[u8]) -> bool {
    let mut offset = 0;
    while let Some(rel) = memchr::memchr(0xAA, &hay[offset..]) {
        let pos = offset + rel;
        if pos >= 2 && hay[pos - 2] == 0xE2 && hay[pos - 1] == 0x84 {
            return true;
        }
        offset = pos + 1;
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AsciiCiOutcome {
    Matched,
    NoRareByte,
    Missed,
}

#[inline]
fn contains_ascii_ci(haystack: &[u8], needle_lower: &[u8], rare_idx: usize) -> AsciiCiOutcome {
    let m = needle_lower.len();
    if m == 0 {
        return AsciiCiOutcome::Matched;
    }
    if haystack.len() < m {
        return AsciiCiOutcome::NoRareByte;
    }
    let rb = needle_lower[rare_idx];
    let rb_alpha = rb.is_ascii_lowercase();
    if m == 1 {
        let found = if rb_alpha {
            memchr::memchr2(rb, rb.to_ascii_uppercase(), haystack).is_some()
        } else {
            memchr::memchr(rb, haystack).is_some()
        };
        return if found { AsciiCiOutcome::Matched } else { AsciiCiOutcome::NoRareByte };
    }
    let tail = m - 1 - rare_idx;
    let check_idx = if rare_idx == 0 { m - 1 } else { 0 };
    let cb = needle_lower[check_idx];
    let cb_mask = if cb.is_ascii_lowercase() { 0x20 } else { 0 };
    let end_limit = haystack.len() - tail;
    let mut offset = 0;
    let mut saw_rare = false;
    if rb_alpha {
        let rb_upper = rb.to_ascii_uppercase();
        while offset + m <= haystack.len() {
            let Some(rel) = memchr::memchr2(rb, rb_upper, &haystack[offset + rare_idx..end_limit]) else {
                return if saw_rare { AsciiCiOutcome::Missed } else { AsciiCiOutcome::NoRareByte };
            };
            saw_rare = true;
            let pos = offset + rel;
            if (haystack[pos + check_idx] | cb_mask) == cb && (m == 2 || haystack[pos..pos + m].eq_ignore_ascii_case(needle_lower)) {
                return AsciiCiOutcome::Matched;
            }
            offset = pos + 1;
        }
    } else {
        while offset + m <= haystack.len() {
            let Some(rel) = memchr::memchr(rb, &haystack[offset + rare_idx..end_limit]) else {
                return if saw_rare { AsciiCiOutcome::Missed } else { AsciiCiOutcome::NoRareByte };
            };
            saw_rare = true;
            let pos = offset + rel;
            if (haystack[pos + check_idx] | cb_mask) == cb && (m == 2 || haystack[pos..pos + m].eq_ignore_ascii_case(needle_lower)) {
                return AsciiCiOutcome::Matched;
            }
            offset = pos + 1;
        }
    }
    if saw_rare {
        AsciiCiOutcome::Missed
    } else {
        AsciiCiOutcome::NoRareByte
    }
}

/// Pre-classified case-insensitive needle that avoids per-node `String` allocations.
#[derive(Debug, Clone)]
pub struct TextMatcher {
    needle: String,
    mode: MatchMode,
    finder: Option<memchr::memmem::Finder<'static>>,
    rare_idx: usize,
}

impl PartialEq for TextMatcher {
    fn eq(&self, other: &Self) -> bool {
        self.needle == other.needle
    }
}

impl Eq for TextMatcher {}

impl TextMatcher {
    pub fn new(raw: &str) -> Self {
        Self::from_folded(fold(raw))
    }

    pub fn from_folded(needle: String) -> Self {
        let mode = if needle.chars().all(is_caseless_char) {
            MatchMode::Caseless
        } else if needle.is_ascii() {
            let bytes = needle.as_bytes();
            MatchMode::Ascii { has_trailing_i: bytes.last() == Some(&b'i'), has_k: bytes.contains(&b'k') }
        } else {
            MatchMode::Unicode
        };
        let finder = match mode {
            MatchMode::Caseless | MatchMode::Unicode => Some(memchr::memmem::Finder::new(needle.as_bytes()).into_owned()),
            MatchMode::Ascii { .. } => None,
        };
        let rare_idx = match mode {
            MatchMode::Ascii { .. } => pick_rarest_ascii_idx(needle.as_bytes()),
            _ => 0,
        };
        Self { needle, mode, finder, rare_idx }
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.needle
    }

    /// True when the folded needle requires at least one non-ASCII byte in any matching haystack.
    #[inline]
    pub fn requires_non_ascii(&self) -> bool {
        !self.needle.is_ascii()
    }

    /// True when `equals_in` can reject any plain text whose byte length differs from `self.needle.len()`.
    #[inline]
    pub fn exact_plain_len(&self) -> Option<usize> {
        match self.mode {
            MatchMode::Caseless => Some(self.needle.len()),
            MatchMode::Ascii { has_k: false, .. } => Some(self.needle.len()),
            MatchMode::Ascii { has_k: true, .. } | MatchMode::Unicode => None,
        }
    }

    #[inline]
    fn find_exact_bytes(&self, haystack: &[u8]) -> bool {
        match &self.finder {
            Some(f) => f.find(haystack).is_some(),
            None => contains_bytes(haystack, self.needle.as_bytes()),
        }
    }

    /// Sound O(1) prefix prefilter using only the first 4 bytes and byte length of `haystack`.
    /// Returning `false` guarantees [`Self::starts_with_in`] would also return `false`.
    #[inline]
    pub fn may_start_with_prefix(&self, prefix: [u8; 4], text_len: usize) -> bool {
        let n = self.needle.as_bytes();
        if n.is_empty() {
            return true;
        }
        match self.mode {
            MatchMode::Caseless => {
                if text_len < n.len() {
                    return false;
                }
                let k = n.len().min(4);
                prefix[..k] == n[..k]
            }
            MatchMode::Ascii { has_trailing_i, has_k } => {
                if text_len < n.len() {
                    return false;
                }
                let b0 = prefix[0];
                let nb0 = n[0];
                if b0 < 0x80 {
                    let m0 = if nb0.is_ascii_lowercase() { 0x20 } else { 0 };
                    if (b0 | m0) != nb0 {
                        return false;
                    }
                    let k = n.len().min(4);
                    for i in 1..k {
                        let bi = prefix[i];
                        if bi >= 0x80 {
                            return true;
                        }
                        let nbi = n[i];
                        let mi = if nbi.is_ascii_lowercase() { 0x20 } else { 0 };
                        if (bi | mi) != nbi {
                            return false;
                        }
                    }
                    true
                } else {
                    (has_trailing_i && nb0 == b'i' && b0 == 0xC4 && prefix[1] == 0xB0)
                        || (has_k && nb0 == b'k' && b0 == 0xE2 && prefix[1] == 0x84 && prefix[2] == 0xAA)
                }
            }
            MatchMode::Unicode => {
                if text_len.saturating_mul(3) < n.len() {
                    return false;
                }
                !(n[0] >= 0x80 && prefix[0] < 0x80)
            }
        }
    }

    /// Whether `fold(haystack)` contains `self.needle`, reusing `scratch` at most once per `haystack`.
    #[inline]
    pub fn contains_in(&self, haystack: &str, scratch: &mut String, folded: &mut bool) -> bool {
        if *folded {
            return self.find_exact_bytes(scratch.as_bytes());
        }
        match self.mode {
            MatchMode::Caseless => self.find_exact_bytes(haystack.as_bytes()),
            MatchMode::Ascii { has_trailing_i, has_k } => {
                let hay = haystack.as_bytes();
                let n = self.needle.as_bytes();
                if hay.len() < n.len() {
                    return false;
                }
                let outcome = contains_ascii_ci(hay, n, self.rare_idx);
                if outcome == AsciiCiOutcome::Matched {
                    return true;
                }
                if !(has_trailing_i || has_k) {
                    return false;
                }
                // If the rarest byte is neither 'i' nor 'k' and never occurred in the valid window,
                // neither U+0130 (`İ`) nor U+212A (`K`) can complete a match.
                let rb = n[self.rare_idx];
                if outcome == AsciiCiOutcome::NoRareByte && rb != b'i' && rb != b'k' {
                    return false;
                }
                if !haystack.is_ascii() && ((has_trailing_i && contains_dotted_i(hay)) || (has_k && contains_kelvin(hay))) {
                    fold_into(haystack, scratch);
                    *folded = true;
                    return contains_bytes(scratch.as_bytes(), n);
                }
                false
            }
            MatchMode::Unicode => {
                if haystack.is_ascii() {
                    return false;
                }
                fold_into(haystack, scratch);
                *folded = true;
                self.find_exact_bytes(scratch.as_bytes())
            }
        }
    }

    /// Whether `fold(haystack)` starts with `self.needle`, reusing `scratch` if needed.
    #[inline]
    pub fn starts_with_in(&self, haystack: &str, scratch: &mut String, folded: &mut bool) -> bool {
        if *folded {
            return scratch.starts_with(&self.needle);
        }
        let n = self.needle.as_bytes();
        match self.mode {
            MatchMode::Caseless => haystack.starts_with(&self.needle),
            MatchMode::Ascii { has_trailing_i, has_k } => {
                let hay = haystack.as_bytes();
                if hay.len() < n.len() {
                    return false;
                }
                if hay[..n.len()].eq_ignore_ascii_case(n) {
                    return true;
                }
                if (has_trailing_i || has_k)
                    && !haystack.is_ascii()
                    && ((has_trailing_i && contains_dotted_i(hay)) || (has_k && contains_kelvin(hay)))
                {
                    fold_into(haystack, scratch);
                    *folded = true;
                    return scratch.starts_with(&self.needle);
                }
                false
            }
            MatchMode::Unicode => {
                if haystack.is_ascii() {
                    return false;
                }
                fold_into(haystack, scratch);
                *folded = true;
                scratch.starts_with(&self.needle)
            }
        }
    }

    /// Whether `fold(haystack) == self.needle`, reusing `scratch` only when required.
    #[inline]
    pub fn equals_in(&self, haystack: &str, scratch: &mut String) -> bool {
        let n = self.needle.as_bytes();
        match self.mode {
            MatchMode::Caseless => haystack.as_bytes() == n,
            MatchMode::Ascii { has_k, .. } => {
                if haystack.is_ascii() {
                    return haystack.len() == n.len() && haystack.as_bytes().eq_ignore_ascii_case(n);
                }
                if !has_k || haystack.len() < n.len() || haystack.len() > n.len().saturating_mul(3) || !contains_kelvin(haystack.as_bytes())
                {
                    return false;
                }
                fold_into(haystack, scratch);
                scratch.as_bytes() == n
            }
            MatchMode::Unicode => {
                if haystack.is_ascii() || haystack.len().saturating_mul(3) < n.len() || haystack.len() > n.len().saturating_mul(4) {
                    return false;
                }
                fold_into(haystack, scratch);
                scratch.as_bytes() == n
            }
        }
    }

    /// Fast exact comparison against `markup::plain_text_cow(text).trim()`, rejecting mismatches
    /// before stripping markup or allocating.
    #[inline]
    pub fn matches_plain_label(&self, text: &str, scratch: &mut String) -> bool {
        let raw = text.trim();
        if self.needle.is_empty() {
            return crate::markup::plain_text_cow(text).trim().is_empty();
        }
        if raw.is_empty() {
            return false;
        }
        if matches!(self.mode, MatchMode::Caseless | MatchMode::Ascii { .. }) && raw.len() < self.needle.len() {
            return false;
        }
        let b0 = raw.as_bytes()[0];
        if !matches!(b0, b'\\' | b'`' | b'[' | b'*' | b'_' | b'~' | b'=' | b'{') {
            let eb0 = self.needle.as_bytes()[0];
            match self.mode {
                MatchMode::Caseless => {
                    if b0 != eb0 {
                        return false;
                    }
                }
                MatchMode::Ascii { has_trailing_i, has_k } => {
                    if b0 < 0x80 {
                        let m0 = if eb0.is_ascii_lowercase() { 0x20 } else { 0 };
                        if (b0 | m0) != eb0 {
                            return false;
                        }
                    } else if !((has_trailing_i && eb0 == b'i' && raw.starts_with('\u{0130}'))
                        || (has_k && eb0 == b'k' && raw.starts_with('\u{212A}')))
                    {
                        return false;
                    }
                }
                MatchMode::Unicode => {
                    if b0 < 0x80 && eb0 >= 0x80 {
                        return false;
                    }
                }
            }
        }
        let label = crate::markup::plain_text_cow(text);
        self.equals_in(label.trim(), scratch)
    }
}

/// Reusable scratch buffers for multi-node [`Query`] evaluation.
#[derive(Debug, Default)]
pub struct SearchScratch {
    text: String,
    note: String,
}

#[derive(Debug, Clone, PartialEq)]
enum Term {
    Text(TextMatcher),
    Tag(TextMatcher),
    Done(bool),
    Kinds(Vec<BlockKind>),
    HasNote,
    HasImage,
    /// Saved as a template (see `Query::set_templates`).
    Template,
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
    new: NodeIdSet,
    /// What `is:template` matches: template IDs live in workspace preferences.
    templates: NodeIdSet,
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
                "is:template" => Term::Template,
                "is:new" => Term::New,
                _ if lower.starts_with("changed:") && parse_span(&lower[8..]).is_some() => Term::Changed(parse_span(&lower[8..]).unwrap()),
                _ if lower.starts_with("date:") && lower.len() > 5 => Term::DatePrefix(resolve_date(&lower[5..])),
                _ if lower.starts_with("before:") && lower.len() > 7 => Term::Before(resolve_date(&lower[7..])),
                _ if lower.starts_with("after:") && lower.len() > 6 => Term::After(resolve_date(&lower[6..])),
                _ if (lower.starts_with('#') || lower.starts_with('@')) && lower.chars().count() > 1 => {
                    Term::Tag(TextMatcher::from_folded(lower))
                }
                _ => Term::Text(TextMatcher::from_folded(lower)),
            };
            terms.push((neg, term));
        }
        Query { terms, raw: input.to_string(), new: Default::default(), templates: Default::default() }
    }

    /// Whether any positive or negated term tests `is:new`.
    pub fn needs_new(&self) -> bool {
        self.terms.iter().any(|(_, t)| matches!(t, Term::New))
    }

    /// The bullets `is:new` matches.
    pub fn set_new(&mut self, ids: std::collections::HashSet<crate::tree::NodeId>) {
        self.new = ids.into_iter().collect();
    }

    /// Whether any positive or negated term tests `is:template`.
    pub fn needs_templates(&self) -> bool {
        self.terms.iter().any(|(_, t)| matches!(t, Term::Template))
    }

    /// The source bullets `is:template` matches.
    pub fn set_templates<I: IntoIterator<Item = crate::tree::NodeId>>(&mut self, ids: I) {
        self.templates = ids.into_iter().collect();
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
                Term::Text(m) | Term::Tag(m) => Some(m.as_str().to_string()),
                Term::DatePrefix(d) => Some(d.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether the query explicitly asks for completed items (`is:done` / `is:completed` / `-is:open`).
    pub fn wants_completed(&self) -> bool {
        self.terms.iter().any(|(neg, t)| matches!((neg, t), (false, Term::Done(true)) | (true, Term::Done(false))))
    }

    /// True when every node matching `self` under `hide_completed` is guaranteed to have matched
    /// `prev` as well (so a filtered outline for `prev` can be refined directly without re-scanning
    /// the whole tree).
    pub fn is_refinement_of(&self, prev: &Query, hide_completed: bool) -> bool {
        if prev.terms.is_empty() || self.terms.is_empty() {
            return false;
        }
        let prev_hide = hide_completed && !prev.wants_completed();
        let new_hide = hide_completed && !self.wants_completed();
        if prev_hide != new_hide {
            return false;
        }
        if prev.needs_new() && self.new != prev.new {
            return false;
        }
        if prev.needs_templates() && self.templates != prev.templates {
            return false;
        }
        prev.terms.iter().all(|(p_neg, p_term)| self.terms.iter().any(|(n_neg, n_term)| term_implies((*n_neg, n_term), (*p_neg, p_term))))
    }

    /// Build a reduced query containing only the terms of `self` not already guaranteed by `prev`.
    pub fn delta_against(&self, prev: &Query) -> Query {
        let terms = self
            .terms
            .iter()
            .filter(|(n_neg, n_term)| !prev.terms.iter().any(|(p_neg, p_term)| term_implies((*p_neg, p_term), (*n_neg, n_term))))
            .cloned()
            .collect();
        Query { terms, raw: self.raw.clone(), new: self.new.clone(), templates: self.templates.clone() }
    }

    /// Evaluate only the delta terms of `self` not already implied by `prev`, assuming `node`
    /// already satisfied `prev`.
    pub fn matches_refinement_with(&self, prev: &Query, node: &Node, now: i64, scratch: &mut SearchScratch) -> bool {
        let mut text_folded = false;
        let mut note_folded = false;
        let mut dates: Option<Vec<&str>> = None;
        for (neg, term) in &self.terms {
            if prev.terms.iter().any(|(p_neg, p_term)| term_implies((*p_neg, p_term), (*neg, term))) {
                continue;
            }
            if !self.eval_term(*neg, term, node, now, scratch, &mut text_folded, &mut note_folded, &mut dates) {
                return false;
            }
        }
        true
    }

    pub fn matches(&self, node: &Node) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        let mut scratch = SearchScratch::default();
        self.matches_with(node, crate::tree::now_millis(), &mut scratch)
    }

    /// Evaluate a whole scan against one instant, including when it spans several frames.
    pub fn matches_at(&self, node: &Node, now: i64) -> bool {
        let mut scratch = SearchScratch::default();
        self.matches_with(node, now, &mut scratch)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn eval_term<'a>(
        &self,
        neg: bool,
        term: &Term,
        node: &'a Node,
        now: i64,
        scratch: &mut SearchScratch,
        text_folded: &mut bool,
        note_folded: &mut bool,
        dates: &mut Option<Vec<&'a str>>,
    ) -> bool {
        let hit = match term {
            Term::Text(m) => {
                m.contains_in(&node.text, &mut scratch.text, text_folded)
                    || (!node.note.is_empty() && m.contains_in(&node.note, &mut scratch.note, note_folded))
            }
            Term::Tag(m) => {
                has_tag_in(&node.text, m, &mut scratch.text, text_folded)
                    || (!node.note.is_empty() && has_tag_in(&node.note, m, &mut scratch.note, note_folded))
            }
            Term::Done(d) => node.completed == *d,
            Term::Kinds(k) => k.contains(&node.kind),
            Term::HasNote => !node.note.trim().is_empty(),
            Term::HasImage => !node.image.is_empty(),
            Term::Template => {
                let id = if node.mirror != crate::tree::ROOT { node.mirror } else { node.id };
                self.templates.contains(&id)
            }
            Term::New => self.new.contains(&node.id),
            Term::Changed(ms) => now - node.modified <= *ms,
            // A date starting with `p` is text of the bullet, so without `p` in it there's none:
            // a substring scan skips parsing almost every bullet.
            Term::DatePrefix(p) => {
                (memchr::memmem::find(node.text.as_bytes(), p.as_bytes()).is_some()
                    || memchr::memmem::find(node.note.as_bytes(), p.as_bytes()).is_some())
                    && dates.get_or_insert_with(|| node_dates(node)).iter().any(|d| d.starts_with(p.as_str()))
            }
            Term::Before(b) => dates.get_or_insert_with(|| node_dates(node)).iter().any(|d| *d < b.as_str()),
            Term::After(a) => dates.get_or_insert_with(|| node_dates(node)).iter().any(|d| *d > a.as_str()),
        };
        hit != neg
    }

    /// Evaluate against `now`, reusing `scratch` across nodes so Unicode case-folding allocates at most once.
    pub fn matches_with(&self, node: &Node, now: i64, scratch: &mut SearchScratch) -> bool {
        if self.terms.is_empty() {
            return true;
        }
        let mut text_folded = false;
        let mut note_folded = false;
        let mut dates: Option<Vec<&str>> = None;
        for (neg, term) in &self.terms {
            if !self.eval_term(*neg, term, node, now, scratch, &mut text_folded, &mut note_folded, &mut dates) {
                return false;
            }
        }
        true
    }
}

#[inline]
fn term_implies(stronger: (bool, &Term), weaker: (bool, &Term)) -> bool {
    if stronger.0 != weaker.0 {
        return false;
    }
    if stronger.1 == weaker.1 {
        return true;
    }
    if stronger.0 {
        return false;
    }
    match (stronger.1, weaker.1) {
        (Term::Text(sm), Term::Text(wm)) => sm.as_str().contains(wm.as_str()),
        (Term::DatePrefix(sp), Term::DatePrefix(wp)) => sp.starts_with(wp.as_str()),
        (Term::Changed(sms), Term::Changed(wms)) => sms <= wms,
        _ => false,
    }
}

fn node_dates(node: &Node) -> Vec<&str> {
    let mut out = crate::markup::dates(&node.text);
    if !node.note.is_empty() {
        out.extend(crate::markup::dates(&node.note));
    }
    out
}

/// Case folding for matching (lowercase; good enough for CJK, which has no case).
pub fn fold(s: &str) -> String {
    s.to_lowercase()
}

/// Case-fold `s` into `out`, reusing its heap allocation.
pub fn fold_into(s: &str, out: &mut String) {
    out.clear();
    if s.is_ascii() {
        out.push_str(s);
        out.make_ascii_lowercase();
        return;
    }
    if s.contains('Σ') {
        out.push_str(&s.to_lowercase());
        return;
    }
    out.reserve(s.len());
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c.to_ascii_lowercase());
        } else {
            out.extend(c.to_lowercase());
        }
    }
}

#[inline]
fn has_tag_in(haystack: &str, m: &TextMatcher, scratch: &mut String, folded: &mut bool) -> bool {
    let tag = m.as_str();
    let Some(&sigil) = tag.as_bytes().first() else { return false };
    if memchr::memchr(sigil, haystack.as_bytes()).is_none() {
        return false;
    }
    if !*folded {
        fold_into(haystack, scratch);
        *folded = true;
    }
    has_tag(scratch, tag)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::{NodeId, NodeIdHasher};
    use std::hash::{Hash, Hasher};

    #[test]
    fn unicode_case_classification_invariants_hold_for_every_scalar() {
        for ch in '\0'..=char::MAX {
            if is_caseless_char(ch) {
                assert!(ch.to_lowercase().eq([ch]), "caseless scalar {ch:?} changed on lowercase");
            }
            let lower_bytes: usize = ch.to_lowercase().map(char::len_utf8).sum();
            assert!(lower_bytes >= 1 && lower_bytes <= ch.len_utf8() * 3, "unexpected expansion on {ch:?}");
            assert!(ch.len_utf8() <= lower_bytes * 4, "unexpected shrinkage on {ch:?}");
            for lc in ch.to_lowercase() {
                if lc != ch {
                    assert!(!is_caseless_char(lc), "{ch:?} lowercased into caseless scalar {lc:?}");
                    if lc.is_ascii() {
                        let expected = (ch.is_ascii_uppercase() && lc == ch.to_ascii_lowercase())
                            || (ch == '\u{0130}' && lc == 'i')
                            || (ch == '\u{212A}' && lc == 'k');
                        assert!(expected, "unexpected non-ASCII -> ASCII lowercase mapping: {ch:?} -> {lc:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn text_matcher_agrees_with_std_lowercase_across_edge_cases() {
        let haystacks = [
            "",
            "a",
            "Whale Ocean",
            "另外维基百科大纲",
            "İstanbul city",
            "300 \u{212A}elvin",
            "\u{212A}elvin",
            "ΟΔΥΣΣΕΥΣ sigma",
            "**Été** en ville",
            "  **É**té  ",
            "[Whale](https://example.com/very/long/path/that/strips/away)",
            "foo_bar",
            "FOO_BAR",
            "foo\x7fbar",
            "@home [tag] 09",
            "`home {tag} 09",
        ];
        let needles = [
            "",
            "w",
            "wh",
            "whale",
            "另",
            "另外",
            "i",
            "is",
            "istanbul",
            "k",
            "kelvin",
            "ς",
            "οδυσσευς",
            "été",
            "foo_bar",
            "_b",
            "@h",
            "[t",
            "09",
            "a",
            "a_b",
        ];
        let mut scratch = String::new();
        for raw_needle in needles {
            let m = TextMatcher::new(raw_needle);
            let want = fold(raw_needle);
            for h in haystacks {
                let h_low = fold(h);
                let mut folded = false;
                assert_eq!(m.contains_in(h, &mut scratch, &mut folded), h_low.contains(&want), "contains({h:?}, {raw_needle:?})");
                let starts = m.starts_with_in(h, &mut scratch, &mut folded);
                assert_eq!(starts, h_low.starts_with(&want), "starts_with({h:?}, {raw_needle:?})");
                let mut prefix = [0u8; 4];
                let k = h.len().min(4);
                prefix[..k].copy_from_slice(&h.as_bytes()[..k]);
                if starts {
                    assert!(m.may_start_with_prefix(prefix, h.len()), "may_start_with_prefix false negative on ({h:?}, {raw_needle:?})");
                }
                let plain = fold(crate::markup::plain_text_cow(h).trim());
                assert_eq!(m.matches_plain_label(h, &mut scratch), plain == want, "label({h:?}, {raw_needle:?})");
            }
        }
    }

    #[test]
    fn node_id_hasher_spreads_sequential_and_random_ids_into_top_and_bottom_bits() {
        let mut h2_tags = std::collections::HashSet::new();
        let mut low_buckets = std::collections::HashSet::new();
        for i in 1..=256u128 {
            let mut h = NodeIdHasher::default();
            NodeId(i).hash(&mut h);
            let v = h.finish();
            h2_tags.insert(v >> 57);
            low_buckets.insert(v & 0xFF);
        }
        assert!(h2_tags.len() >= 64, "top 7 H2 bits must vary for sequential NodeIds: {}", h2_tags.len());
        assert!(low_buckets.len() >= 128, "low bucket bits must vary for sequential NodeIds: {}", low_buckets.len());
    }

    #[test]
    fn is_template_matches_positive_negated_and_mirrors() {
        let mut tree = crate::tree::Tree::new();
        let tpl = tree.create_at(crate::tree::ROOT, 0, "Equation template");
        let plain = tree.create_at(crate::tree::ROOT, 1, "Ordinary bullet");
        let mirror = tree.create_mirror(tpl, crate::tree::ROOT, 2).unwrap();

        let mut q = Query::parse("is:template");
        assert!(q.needs_templates());
        q.set_templates([tpl]);
        assert!(q.matches(tree.node(tpl)));
        assert!(q.matches(tree.node(mirror)));
        assert!(!q.matches(tree.node(plain)));

        let mut neg = Query::parse("-is:template");
        assert!(neg.needs_templates());
        neg.set_templates([tpl]);
        assert!(!neg.matches(tree.node(tpl)));
        assert!(neg.matches(tree.node(plain)));
    }

    #[test]
    fn ascii_dotted_i_and_kelvin_edge_cases_match_std_lowercase() {
        let cases = [
            ("l\u{0130}", "li", true),
            ("L\u{0130}ne", "li", true),
            ("\u{0130}", "i", true),
            ("\u{0130}stanbul", "is", false), // 'İ' folds to "i\u{0307}", not "i" + "s"
            ("\u{0130}stanbul", "i", true),
            ("另外维基百科大纲性能测试", "li", false),
            ("另外维基百科大纲性能测试", "i", false),
            ("300 \u{212A}elvin", "kelvin", true),
            ("300 \u{212A}elvin", "k", true),
            ("a\u{212A}", "ak", true),
            ("\u{212A}z", "kz", true),
            ("另外维基百科", "kz", false),
        ];
        let mut scratch = String::new();
        for (hay, needle, expect) in cases {
            let m = TextMatcher::new(needle);
            let mut folded = false;
            assert_eq!(m.contains_in(hay, &mut scratch, &mut folded), expect, "contains({hay:?}, {needle:?})");
            assert_eq!(fold(hay).contains(&fold(needle)), expect, "std lowercase sanity({hay:?}, {needle:?})");
        }
    }

    #[test]
    fn query_refinement_and_delta_matching_cover_monotonic_and_non_monotonic_cases() {
        let mut tree = crate::tree::Tree::new();
        let a = tree.create_at(crate::tree::ROOT, 0, "whale ocean outline");
        let b = tree.create_at(crate::tree::ROOT, 1, "whale bridge");
        let c = tree.create_at(crate::tree::ROOT, 2, "outline layout");
        let d = tree.create_at(crate::tree::ROOT, 3, "is:done literal #rust");

        // Positive monotonic refinements
        assert!(Query::parse("wh").is_refinement_of(&Query::parse("w"), true));
        assert!(Query::parse("whale").is_refinement_of(&Query::parse("wh"), true));
        assert!(Query::parse("li").is_refinement_of(&Query::parse("l"), true));
        assert!(Query::parse("whale ocean").is_refinement_of(&Query::parse("whale"), true));
        assert!(Query::parse("另外").is_refinement_of(&Query::parse("另"), true));
        assert!(Query::parse("date:2026-11").is_refinement_of(&Query::parse("date:2026"), true));
        assert!(Query::parse("#rust whale").is_refinement_of(&Query::parse("#rust"), true));

        // Negative / non-monotonic cases
        assert!(!Query::parse("is:done").is_refinement_of(&Query::parse("is:d"), true));
        assert!(!Query::parse("is:done").is_refinement_of(&Query::parse("is:d"), false));
        assert!(!Query::parse("-wh").is_refinement_of(&Query::parse("-w"), true));
        assert!(!Query::parse("#rust").is_refinement_of(&Query::parse("#ru"), true));
        assert!(!Query::parse("hit is:done").is_refinement_of(&Query::parse("hit"), true));
        assert!(Query::parse("hit is:done").is_refinement_of(&Query::parse("hit"), false));
        assert!(!Query::parse("w").is_refinement_of(&Query::parse(""), true));
        assert!(!Query::parse("").is_refinement_of(&Query::parse("w"), true));

        // Delta matching matches full query on all nodes that matched `prev`.
        let now = crate::tree::now_millis();
        let mut scratch = SearchScratch::default();
        for (p_raw, n_raw) in [("w", "wh"), ("wh", "whale"), ("whale", "whale ocean"), ("l", "li")] {
            let prev = Query::parse(p_raw);
            let next = Query::parse(n_raw);
            assert!(next.is_refinement_of(&prev, true));
            let delta = next.delta_against(&prev);
            for id in [a, b, c, d] {
                let node = tree.node(id);
                if prev.matches_with(node, now, &mut scratch) {
                    let full = next.matches_with(node, now, &mut scratch);
                    assert_eq!(next.matches_refinement_with(&prev, node, now, &mut scratch), full);
                    assert_eq!(delta.matches_with(node, now, &mut scratch), full);
                }
            }
        }
    }
}

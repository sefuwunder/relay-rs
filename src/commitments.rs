//! Commitments tracker + decision log: port of `src/commitments.ts`.
//!
//! All deterministic and offline: regex heuristics plus a per-conversation
//! learned-pattern loop. Nothing is ever auto-created — suggestions always
//! wait for an explicit user Confirm.
//!
//! The TS heuristics are regexes and there is no regex crate in the minimal
//! set, so this module carries a small backtracking engine (`re`) covering
//! exactly the constructs those patterns use (literals, `\b \s \d \w`,
//! classes, greedy quantifiers, groups, alternation, `^`/`$` with the `m`
//! flag, ASCII case-insensitivity). Match preference follows JS: leftmost
//! start, alternations in source order, quantifiers greedy with backtracking.
//!
//! DB functions take `&Db` (the TS singleton) and return `Result<_, String>`
//! with the TS error strings verbatim. Multi-step operations run inside one
//! `with_conn` closure so the connection lock is taken once.

use crate::dates::parse_date_time;
use crate::db::{now_iso, now_millis, uid, Db, Message};
use crate::tz::{civil_from_days, days_from_civil, local_zone, parse_iso_millis};
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;

// ---------- mini regex engine (the subset the TS patterns use) ----------

mod re {
    #[derive(Clone, Debug)]
    enum Atom {
        Char(char),
        Any,
        Class {
            neg: bool,
            ranges: Vec<(char, char)>,
            digit: bool,
            ndigit: bool,
            space: bool,
            nspace: bool,
            word: bool,
            nword: bool,
        },
        Group(Vec<Vec<Node>>),
        WordB,
        NWordB,
        Start,
        End,
    }

    #[derive(Clone, Debug)]
    struct Node {
        atom: Atom,
        min: u32,
        max: Option<u32>,
    }

    pub struct Regex {
        alts: Vec<Vec<Node>>,
        ci: bool,
        multiline: bool,
    }

    pub fn is_word(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '_'
    }
    /// JS `\s` / `String.prototype.trim` whitespace.
    pub fn is_space(c: char) -> bool {
        matches!(
            c,
            '\t' | '\n'
                | '\u{000b}'
                | '\u{000c}'
                | '\r'
                | ' '
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
        )
    }

    struct Parser {
        chars: Vec<char>,
        pos: usize,
    }

    impl Parser {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }
        fn bump(&mut self) -> Option<char> {
            let c = self.peek()?;
            self.pos += 1;
            Some(c)
        }
        fn expect(&mut self, c: char) {
            assert_eq!(self.bump(), Some(c), "regex parse: expected {c}");
        }

        fn parse_alt(&mut self) -> Vec<Vec<Node>> {
            let mut alts = vec![self.parse_seq()];
            while self.peek() == Some('|') {
                self.pos += 1;
                alts.push(self.parse_seq());
            }
            alts
        }

        fn parse_seq(&mut self) -> Vec<Node> {
            let mut nodes = Vec::new();
            while let Some(c) = self.peek() {
                if c == '|' || c == ')' {
                    break;
                }
                let atom = self.parse_atom();
                let (min, max) = self.parse_quantifier();
                nodes.push(Node { atom, min, max });
            }
            nodes
        }

        fn parse_quantifier(&mut self) -> (u32, Option<u32>) {
            match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    (0, None)
                }
                Some('+') => {
                    self.pos += 1;
                    (1, None)
                }
                Some('?') => {
                    self.pos += 1;
                    (0, Some(1))
                }
                Some('{') => {
                    // {n} {n,} {n,m}; anything else is a literal '{' (Annex B).
                    let save = self.pos;
                    self.pos += 1;
                    let lo = self.parse_uint();
                    let out = match (lo, self.peek()) {
                        (Some(n), Some('}')) => {
                            self.pos += 1;
                            Some((n, Some(n)))
                        }
                        (Some(n), Some(',')) => {
                            self.pos += 1;
                            if self.peek() == Some('}') {
                                self.pos += 1;
                                Some((n, None))
                            } else if let Some(m) = self.parse_uint() {
                                if self.peek() == Some('}') {
                                    self.pos += 1;
                                    Some((n, Some(m)))
                                } else {
                                    None
                                }
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                    match out {
                        Some(q) => q,
                        None => {
                            self.pos = save;
                            (1, Some(1))
                        }
                    }
                }
                _ => (1, Some(1)),
            }
        }

        fn parse_uint(&mut self) -> Option<u32> {
            let start = self.pos;
            let mut v: u64 = 0;
            while let Some(c) = self.peek() {
                if !c.is_ascii_digit() {
                    break;
                }
                v = v * 10 + (c as u64 - '0' as u64);
                self.pos += 1;
            }
            if self.pos == start {
                None
            } else {
                Some(v.min(u32::MAX as u64) as u32)
            }
        }

        fn parse_atom(&mut self) -> Atom {
            match self.bump().expect("regex parse: atom") {
                '(' => {
                    if self.peek() == Some('?') {
                        self.pos += 1;
                        self.expect(':');
                    }
                    let alts = self.parse_alt();
                    self.expect(')');
                    Atom::Group(alts)
                }
                '[' => self.parse_class(),
                '.' => Atom::Any,
                '^' => Atom::Start,
                '$' => Atom::End,
                '\\' => match self.bump().expect("regex parse: escape") {
                    'b' => Atom::WordB,
                    'B' => Atom::NWordB,
                    'd' => class_atom(|a| a.2 = true),
                    'D' => class_atom(|a| a.3 = true),
                    's' => class_atom(|a| a.4 = true),
                    'S' => class_atom(|a| a.5 = true),
                    'w' => class_atom(|a| a.6 = true),
                    'W' => class_atom(|a| a.7 = true),
                    'n' => Atom::Char('\n'),
                    'r' => Atom::Char('\r'),
                    't' => Atom::Char('\t'),
                    'v' => Atom::Char('\u{000b}'),
                    'f' => Atom::Char('\u{000c}'),
                    '0' => Atom::Char('\0'),
                    c => Atom::Char(c),
                },
                c => Atom::Char(c),
            }
        }

        fn parse_class(&mut self) -> Atom {
            let mut neg = false;
            if self.peek() == Some('^') {
                neg = true;
                self.pos += 1;
            }
            let mut ranges: Vec<(char, char)> = Vec::new();
            let (mut digit, mut ndigit, mut space, mut nspace, mut word, mut nword) =
                (false, false, false, false, false, false);
            let mut first = true;
            loop {
                let c = self.bump().expect("regex parse: class");
                if c == ']' && !first {
                    break;
                }
                first = false;
                // One class item: either a \d-style set or a single char
                // (possibly the low end of a range).
                let lo: Option<char> = if c == '\\' {
                    match self.bump().expect("regex parse: class escape") {
                        'd' => {
                            digit = true;
                            None
                        }
                        'D' => {
                            ndigit = true;
                            None
                        }
                        's' => {
                            space = true;
                            None
                        }
                        'S' => {
                            nspace = true;
                            None
                        }
                        'w' => {
                            word = true;
                            None
                        }
                        'W' => {
                            nword = true;
                            None
                        }
                        'n' => Some('\n'),
                        'r' => Some('\r'),
                        't' => Some('\t'),
                        'v' => Some('\u{000b}'),
                        'f' => Some('\u{000c}'),
                        'b' => Some('\u{0008}'),
                        other => Some(other),
                    }
                } else {
                    Some(c)
                };
                if let Some(lo) = lo {
                    if self.peek() == Some('-')
                        && self.chars.get(self.pos + 1).copied() != Some(']')
                        && self.pos + 1 < self.chars.len()
                    {
                        self.pos += 1; // '-'
                        let hi = match self.bump().expect("regex parse: range") {
                            '\\' => match self.bump().expect("regex parse: range escape") {
                                'n' => '\n',
                                'r' => '\r',
                                't' => '\t',
                                other => other,
                            },
                            other => other,
                        };
                        ranges.push((lo, hi));
                    } else {
                        ranges.push((lo, lo));
                    }
                }
            }
            Atom::Class {
                neg,
                ranges,
                digit,
                ndigit,
                space,
                nspace,
                word,
                nword,
            }
        }
    }

    fn class_atom(
        set: impl FnOnce(&mut (bool, Vec<(char, char)>, bool, bool, bool, bool, bool, bool)),
    ) -> Atom {
        let mut t = (false, Vec::new(), false, false, false, false, false, false);
        set(&mut t);
        Atom::Class {
            neg: t.0,
            ranges: t.1,
            digit: t.2,
            ndigit: t.3,
            space: t.4,
            nspace: t.5,
            word: t.6,
            nword: t.7,
        }
    }

    struct Ctx<'a> {
        text: &'a [char],
        ci: bool,
        multiline: bool,
    }

    impl Ctx<'_> {
        fn char_eq(&self, a: char, b: char) -> bool {
            if self.ci {
                a.eq_ignore_ascii_case(&b)
            } else {
                a == b
            }
        }

        fn atom_char(&self, atom: &Atom, c: char) -> bool {
            match atom {
                Atom::Char(want) => self.char_eq(c, *want),
                // JS `.` excludes line terminators.
                Atom::Any => !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'),
                Atom::Class {
                    neg,
                    ranges,
                    digit,
                    ndigit,
                    space,
                    nspace,
                    word,
                    nword,
                } => {
                    let mut hit = ranges.iter().any(|(lo, hi)| {
                        (*lo <= c && c <= *hi)
                            || (self.ci
                                && c.is_ascii_alphabetic()
                                && {
                                    let f = if c.is_ascii_uppercase() {
                                        c.to_ascii_lowercase()
                                    } else {
                                        c.to_ascii_uppercase()
                                    };
                                    *lo <= f && f <= *hi
                                })
                    });
                    if *digit && c.is_ascii_digit() {
                        hit = true;
                    }
                    if *ndigit && !c.is_ascii_digit() {
                        hit = true;
                    }
                    if *space && is_space(c) {
                        hit = true;
                    }
                    if *nspace && !is_space(c) {
                        hit = true;
                    }
                    if *word && is_word(c) {
                        hit = true;
                    }
                    if *nword && !is_word(c) {
                        hit = true;
                    }
                    hit != *neg
                }
                _ => false,
            }
        }

        fn assertion(&self, atom: &Atom, pos: usize) -> bool {
            match atom {
                Atom::WordB | Atom::NWordB => {
                    let before = pos > 0 && is_word(self.text[pos - 1]);
                    let after = pos < self.text.len() && is_word(self.text[pos]);
                    (before != after) == matches!(atom, Atom::WordB)
                }
                Atom::Start => pos == 0 || (self.multiline && self.text[pos - 1] == '\n'),
                Atom::End => {
                    pos == self.text.len()
                        || (self.multiline && self.text[pos] == '\n')
                }
                _ => false,
            }
        }

        fn match_alts(
            &self,
            alts: &[Vec<Node>],
            pos: usize,
            cont: &dyn Fn(usize) -> Option<usize>,
        ) -> Option<usize> {
            for seq in alts {
                if let Some(e) = self.match_seq(seq, pos, cont) {
                    return Some(e);
                }
            }
            None
        }

        fn match_seq(
            &self,
            nodes: &[Node],
            pos: usize,
            cont: &dyn Fn(usize) -> Option<usize>,
        ) -> Option<usize> {
            match nodes.split_first() {
                None => cont(pos),
                Some((first, rest)) => {
                    self.match_node(first, pos, &|p| self.match_seq(rest, p, cont))
                }
            }
        }

        fn match_node(
            &self,
            node: &Node,
            pos: usize,
            cont: &dyn Fn(usize) -> Option<usize>,
        ) -> Option<usize> {
            match &node.atom {
                Atom::WordB | Atom::NWordB | Atom::Start | Atom::End => {
                    if self.assertion(&node.atom, pos) {
                        cont(pos)
                    } else {
                        None
                    }
                }
                Atom::Group(alts) => self.match_group_rep(alts, node, 0, pos, cont),
                atom => {
                    // Single-char atom: count the run iteratively (a long
                    // `.*`/`\s+` must not recurse per char), then try
                    // greedy-longest first with backtracking.
                    let cap = node.max.map(|m| m as usize).unwrap_or(usize::MAX);
                    let mut run = 0;
                    while run < cap
                        && pos + run < self.text.len()
                        && self.atom_char(atom, self.text[pos + run])
                    {
                        run += 1;
                    }
                    let mut k = run;
                    loop {
                        if k >= node.min as usize {
                            if let Some(e) = cont(pos + k) {
                                return Some(e);
                            }
                        }
                        if k == 0 {
                            return None;
                        }
                        k -= 1;
                    }
                }
            }
        }

        fn match_group_rep(
            &self,
            alts: &[Vec<Node>],
            node: &Node,
            count: u32,
            pos: usize,
            cont: &dyn Fn(usize) -> Option<usize>,
        ) -> Option<usize> {
            // Greedy: one more repetition first. An empty repetition ends
            // the loop in JS; the patterns here never quantify a group
            // that can match empty, so empty reps simply don't extend.
            if node.max.map(|m| count < m).unwrap_or(true) {
                let more = self.match_alts(alts, pos, &|p| {
                    if p == pos {
                        None
                    } else {
                        self.match_group_rep(alts, node, count + 1, p, cont)
                    }
                });
                if more.is_some() {
                    return more;
                }
            }
            if count >= node.min {
                cont(pos)
            } else {
                None
            }
        }

        /// Leftmost match at or after char offset `from`: (start, end).
        fn find_from(&self, alts: &[Vec<Node>], from: usize) -> Option<(usize, usize)> {
            // `^`-anchored (non-multiline) patterns only match at 0.
            let anchored = !self.multiline
                && alts.iter().all(|seq| {
                    matches!(seq.first().map(|n| &n.atom), Some(Atom::Start))
                });
            let last_start = if anchored { 0 } else { self.text.len() };
            let mut start = from;
            while start <= last_start {
                if let Some(end) = self.match_alts(alts, start, &|p| Some(p)) {
                    return Some((start, end));
                }
                start += 1;
            }
            None
        }
    }

    impl Regex {
        pub fn new(pattern: &str, ci: bool, multiline: bool) -> Regex {
            let mut p = Parser {
                chars: pattern.chars().collect(),
                pos: 0,
            };
            let alts = p.parse_alt();
            assert_eq!(p.pos, p.chars.len(), "regex parse: trailing input");
            Regex {
                alts,
                ci,
                multiline,
            }
        }

        fn ctx<'a>(&self, text: &'a [char]) -> Ctx<'a> {
            Ctx {
                text,
                ci: self.ci,
                multiline: self.multiline,
            }
        }

        pub fn is_match(&self, text: &str) -> bool {
            let chars: Vec<char> = text.chars().collect();
            self.ctx(&chars).find_from(&self.alts, 0).is_some()
        }

        /// JS `String.replace(/…/g, repl)` with a literal replacement.
        pub fn replace_all(&self, text: &str, repl: &str) -> String {
            let chars: Vec<char> = text.chars().collect();
            let ctx = self.ctx(&chars);
            let mut out = String::new();
            let mut last = 0usize;
            while let Some((s, e)) = ctx.find_from(&self.alts, last) {
                out.extend(&chars[last..s]);
                out.push_str(repl);
                if e == s {
                    // Empty match: JS copies one unit and advances past it.
                    if e < chars.len() {
                        out.push(chars[e]);
                        last = e + 1;
                    } else {
                        last = e + 1;
                        break;
                    }
                } else {
                    last = e;
                }
                if last > chars.len() {
                    break;
                }
            }
            if last <= chars.len() {
                out.extend(&chars[last.min(chars.len())..]);
            }
            out
        }
    }
}

// ---------- JS string helpers ----------

fn js_trim(s: &str) -> &str {
    s.trim_matches(re::is_space)
}

/// JS `String.slice(0, n)` in UTF-16 code units (a split surrogate pair
/// drops the lone half — Rust strings cannot hold it).
fn js_slice(s: &str, n: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in s.chars() {
        let w = c.len_utf16();
        if units + w > n {
            break;
        }
        units += w;
        out.push(c);
    }
    out
}

fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// `q.replace(/[\\%_]/g, x => "\\" + x)` for LIKE patterns.
fn like_escape(q: &str) -> String {
    let mut out = String::new();
    for c in q.chars() {
        if matches!(c, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn dedupe(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for it in items {
        if !out.contains(it) {
            out.push(it.clone());
        }
    }
    out
}

type CResult<T> = crate::db::Result<T>;

fn err<T>(msg: impl Into<String>) -> CResult<T> {
    Err(crate::db::DbError(msg.into()))
}

fn map_err<T>(r: CResult<T>) -> Result<T, String> {
    r.map_err(|e| e.0)
}

// ---------- local-day helpers ----------

fn fmt_day(y: i64, m: i64, d: i64) -> String {
    format!("{y}-{m:02}-{d:02}")
}

/// Server-local calendar day as YYYY-MM-DD (the machine's own timezone).
/// `d.setDate(d.getDate() + offsetDays)` — civil-date arithmetic.
pub fn local_day(offset_days: i64) -> String {
    let zone = local_zone();
    let (y, m, d, ..) = zone.local_parts(now_millis());
    let (y, m, d) = civil_from_days(days_from_civil(y, m, d) + offset_days);
    fmt_day(y, m, d)
}

/// Local day of an ISO timestamp, for nudge cadence comparisons.
pub fn local_day_of(iso: &str) -> String {
    match parse_iso_millis(iso) {
        None => String::new(),
        Some(t) => {
            let (y, m, d, ..) = local_zone().local_parts(t);
            fmt_day(y, m, d)
        }
    }
}

// ---------- types ----------

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Commitment {
    pub id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
    /// 'me' or a contact id.
    pub owner: String,
    /// YYYY-MM-DD or ''.
    pub due_date: String,
    /// HH:MM or ''.
    pub due_time: String,
    /// open | done | dismissed
    pub status: String,
    /// manual | suggested
    pub source: String,
    pub last_nudged_at: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Decision {
    pub id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub text: String,
    /// JSON array of 'me' + contact ids.
    pub participants: String,
    pub decided_at: String,
    pub source: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Suggestion {
    pub id: String,
    pub conversation_id: String,
    pub message_id: String,
    /// 'commitment' | 'decision' (serde name is the TS field).
    #[serde(rename = "class")]
    pub class_: String,
    /// "Suggested because: …" transparency line.
    pub reason: String,
    pub due_date: String,
    pub due_time: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Pattern {
    pub pattern: String,
    #[serde(rename = "class")]
    pub class_: String,
    pub scope: String,
    pub confirms: i64,
    pub dismissals: i64,
    pub retired: String,
    pub first_seen: String,
    pub last_seen: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct GlobalCommitment {
    #[serde(flatten)]
    pub commitment: Commitment,
    pub conversation_title: String,
    pub archived: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct GlobalDecision {
    #[serde(flatten)]
    pub decision: Decision,
    pub conversation_title: String,
    pub archived: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SuggestionWithMessage {
    #[serde(flatten)]
    pub suggestion: Suggestion,
    pub body: Option<String>,
    pub direction: Option<String>,
}

const COMMIT_COLS: &str = "id, conversation_id, message_id, text, owner, due_date, \
    due_time, status, source, last_nudged_at, created_at";
const DECISION_COLS: &str =
    "id, conversation_id, message_id, text, participants, decided_at, source, created_at";
const SUGGESTION_COLS: &str =
    "id, conversation_id, message_id, class, reason, due_date, due_time, created_at";
const PATTERN_COLS: &str =
    "pattern, class, scope, confirms, dismissals, retired, first_seen, last_seen";

fn commitment_from_row(row: &Row) -> rusqlite::Result<Commitment> {
    Ok(Commitment {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        message_id: row.get(2)?,
        text: row.get(3)?,
        owner: row.get(4)?,
        due_date: row.get(5)?,
        due_time: row.get(6)?,
        status: row.get(7)?,
        source: row.get(8)?,
        last_nudged_at: row.get(9)?,
        created_at: row.get(10)?,
    })
}

fn decision_from_row(row: &Row) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        message_id: row.get(2)?,
        text: row.get(3)?,
        participants: row.get(4)?,
        decided_at: row.get(5)?,
        source: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn suggestion_from_row(row: &Row) -> rusqlite::Result<Suggestion> {
    Ok(Suggestion {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        message_id: row.get(2)?,
        class_: row.get(3)?,
        reason: row.get(4)?,
        due_date: row.get(5)?,
        due_time: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn pattern_from_row(row: &Row) -> rusqlite::Result<Pattern> {
    Ok(Pattern {
        pattern: row.get(0)?,
        class_: row.get(1)?,
        scope: row.get(2)?,
        confirms: row.get(3)?,
        dismissals: row.get(4)?,
        retired: row.get(5)?,
        first_seen: row.get(6)?,
        last_seen: row.get(7)?,
    })
}

fn valid_due_date(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

fn valid_due_time(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 5
        && b[0].is_ascii_digit()
        && b[1].is_ascii_digit()
        && b[2] == b':'
        && b[3].is_ascii_digit()
        && b[4].is_ascii_digit()
}

// ---------- commitments ----------

#[derive(Clone, Debug, Default)]
pub struct NewCommitment {
    pub conversation_id: String,
    pub message_id: Option<String>,
    pub text: String,
    pub owner: Option<String>,
    pub due_date: Option<String>,
    pub due_time: Option<String>,
    pub source: Option<String>,
}

fn create_commitment_conn(conn: &Connection, c: &NewCommitment) -> CResult<Commitment> {
    let text = js_slice(js_trim(&c.text), 500);
    if text.is_empty() {
        return err("Give the commitment some text.");
    }
    if let Some(d) = c.due_date.as_deref().filter(|d| !d.is_empty()) {
        if !valid_due_date(d) {
            return err("Bad due date.");
        }
    }
    if let Some(t) = c.due_time.as_deref().filter(|t| !t.is_empty()) {
        if !valid_due_time(t) {
            return err("Bad due time.");
        }
    }
    let row = Commitment {
        id: uid(),
        conversation_id: c.conversation_id.clone(),
        message_id: c.message_id.clone().unwrap_or_default(),
        text,
        owner: c
            .owner
            .clone()
            .filter(|o| !o.is_empty())
            .unwrap_or_else(|| "me".to_string()),
        due_date: c.due_date.clone().unwrap_or_default(),
        due_time: c.due_time.clone().unwrap_or_default(),
        status: "open".to_string(),
        source: if c.source.as_deref() == Some("suggested") {
            "suggested".to_string()
        } else {
            "manual".to_string()
        },
        last_nudged_at: String::new(),
        created_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO commitments \
         (id, conversation_id, message_id, text, owner, due_date, due_time, status, source, last_nudged_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.conversation_id,
            row.message_id,
            row.text,
            row.owner,
            row.due_date,
            row.due_time,
            row.status,
            row.source,
            row.last_nudged_at,
            row.created_at
        ],
    )?;
    Ok(row)
}

pub fn create_commitment(db: &Db, c: &NewCommitment) -> Result<Commitment, String> {
    map_err(db.with_conn(|conn| create_commitment_conn(conn, c)))
}

fn get_commitment_conn(conn: &Connection, id: &str) -> CResult<Option<Commitment>> {
    Ok(conn
        .query_row(
            &format!("SELECT {COMMIT_COLS} FROM commitments WHERE id = ?"),
            params![id],
            commitment_from_row,
        )
        .optional()?)
}

pub fn get_commitment(db: &Db, id: &str) -> Result<Option<Commitment>, String> {
    map_err(db.with_conn(|conn| get_commitment_conn(conn, id)))
}

pub fn list_commitments(
    db: &Db,
    conv_id: &str,
    q: &str,
    status: &str,
) -> Result<Vec<Commitment>, String> {
    map_err(db.with_conn(|conn| {
        let mut sql =
            format!("SELECT {COMMIT_COLS} FROM commitments WHERE conversation_id = ?");
        let mut args: Vec<String> = vec![conv_id.to_string()];
        if !status.is_empty() {
            sql += " AND status = ?";
            args.push(status.to_string());
        }
        if !q.is_empty() {
            sql += " AND text LIKE ? ESCAPE '\\'";
            args.push(format!("%{}%", like_escape(q)));
        }
        sql += " ORDER BY CASE WHEN due_date = '' THEN 1 ELSE 0 END, due_date, created_at DESC";
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), commitment_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }))
}

#[derive(Clone, Debug, Default)]
pub struct CommitmentPatch {
    pub text: Option<String>,
    pub owner: Option<String>,
    pub due_date: Option<String>,
    pub due_time: Option<String>,
    pub status: Option<String>,
}

pub fn patch_commitment(
    db: &Db,
    id: &str,
    patch: &CommitmentPatch,
) -> Result<Option<Commitment>, String> {
    map_err(db.with_conn(|conn| {
        let cur = match get_commitment_conn(conn, id)? {
            Some(c) => c,
            None => return Ok(None),
        };
        let mut next = cur.clone();
        if let Some(text) = &patch.text {
            let t = js_slice(js_trim(text), 500);
            if t.is_empty() {
                return err("Give the commitment some text.");
            }
            next.text = t;
        }
        if let Some(owner) = &patch.owner {
            next.owner = if owner.is_empty() {
                "me".to_string()
            } else {
                owner.clone()
            };
        }
        if let Some(due_date) = &patch.due_date {
            if !due_date.is_empty() && !valid_due_date(due_date) {
                return err("Bad due date.");
            }
            if *due_date != cur.due_date {
                next.last_nudged_at = String::new(); // due again on the new date
            }
            next.due_date = due_date.clone();
        }
        if let Some(due_time) = &patch.due_time {
            if !due_time.is_empty() && !valid_due_time(due_time) {
                return err("Bad due time.");
            }
            next.due_time = due_time.clone();
        }
        if let Some(status) = &patch.status {
            if *status != cur.status {
                let allowed: &[&str] = match cur.status.as_str() {
                    "open" => &["done", "dismissed"],
                    "done" => &["open"],
                    "dismissed" => &["open"],
                    _ => &[],
                };
                if !allowed.contains(&status.as_str()) {
                    return err(format!(
                        "Can't move a commitment from {} to {}.",
                        cur.status, status
                    ));
                }
                next.status = status.clone();
            }
        }
        conn.execute(
            "UPDATE commitments SET text = ?, owner = ?, due_date = ?, due_time = ?, status = ?, last_nudged_at = ? WHERE id = ?",
            params![
                next.text,
                next.owner,
                next.due_date,
                next.due_time,
                next.status,
                next.last_nudged_at,
                id
            ],
        )?;
        get_commitment_conn(conn, id)
    }))
}

pub fn delete_commitment(db: &Db, id: &str) -> Result<bool, String> {
    map_err(db.with_conn(|conn| {
        Ok(conn.execute("DELETE FROM commitments WHERE id = ?", params![id])? > 0)
    }))
}

/// What the poller should nudge right now: open, dated, due today or past,
/// and not already nudged today (local calendar days).
pub fn list_due_commitments(db: &Db) -> Result<Vec<Commitment>, String> {
    let today = local_day(0);
    map_err(db.with_conn(|conn| {
        let mut stmt = conn.prepare(&format!(
            "SELECT {COMMIT_COLS} FROM commitments WHERE status = 'open' AND due_date != '' AND due_date <= ? ORDER BY due_date"
        ))?;
        let rows = stmt.query_map(params![today], commitment_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            let r = r?;
            if r.last_nudged_at.is_empty() || local_day_of(&r.last_nudged_at) < today {
                out.push(r);
            }
        }
        Ok(out)
    }))
}

pub fn record_nudge(db: &Db, id: &str) -> Result<Option<Commitment>, String> {
    map_err(db.with_conn(|conn| {
        conn.execute(
            "UPDATE commitments SET last_nudged_at = ? WHERE id = ?",
            params![now_iso(), id],
        )?;
        get_commitment_conn(conn, id)
    }))
}

/// Global open-commitment view across conversations.
pub fn list_all_commitments(
    db: &Db,
    q: &str,
    include_archived: bool,
) -> Result<Vec<GlobalCommitment>, String> {
    map_err(db.with_conn(|conn| {
        let cols = COMMIT_COLS
            .split(", ")
            .map(|c| format!("c.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!(
            "SELECT {cols}, conv.archived AS archived, \
               COALESCE(NULLIF(conv.name, ''), (SELECT co.name FROM contacts co JOIN members m ON m.contact_id = co.id WHERE m.conversation_id = conv.id ORDER BY co.name LIMIT 1), 'Conversation') AS conversation_title \
             FROM commitments c JOIN conversations conv ON conv.id = c.conversation_id \
             WHERE c.status = 'open'"
        );
        let mut args: Vec<String> = Vec::new();
        if !include_archived {
            sql += " AND conv.archived = 0";
        }
        if !q.is_empty() {
            sql += " AND c.text LIKE ? ESCAPE '\\'";
            args.push(format!("%{}%", like_escape(q)));
        }
        sql += " ORDER BY CASE WHEN c.due_date = '' THEN 1 ELSE 0 END, c.due_date, c.created_at DESC";
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            Ok(GlobalCommitment {
                commitment: commitment_from_row(row)?,
                archived: row.get(11)?,
                conversation_title: row.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }))
}

// ---------- decisions ----------

#[derive(Clone, Debug, Default)]
pub struct NewDecision {
    pub conversation_id: String,
    pub message_id: Option<String>,
    pub text: String,
    pub participants: Option<Vec<String>>,
    pub source: Option<String>,
    pub decided_at: Option<String>,
}

fn create_decision_conn(conn: &Connection, d: &NewDecision) -> CResult<Decision> {
    let text = js_slice(js_trim(&d.text), 500);
    if text.is_empty() {
        return err("Give the decision some text.");
    }
    let mut decided_at = now_iso();
    if let Some(raw) = d.decided_at.as_deref().filter(|s| !s.is_empty()) {
        match parse_iso_millis(raw).and_then(crate::tz::iso_from_millis) {
            Some(iso) => decided_at = iso,
            None => return err("That decision date doesn't parse."),
        }
    }
    let participants = match &d.participants {
        Some(p) if !p.is_empty() => dedupe(p),
        _ => vec!["me".to_string()],
    };
    let row = Decision {
        id: uid(),
        conversation_id: d.conversation_id.clone(),
        message_id: d.message_id.clone().unwrap_or_default(),
        text,
        participants: serde_json::to_string(&participants).unwrap_or_else(|_| "[]".into()),
        decided_at,
        source: if d.source.as_deref() == Some("suggested") {
            "suggested".to_string()
        } else {
            "manual".to_string()
        },
        created_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO decisions \
         (id, conversation_id, message_id, text, participants, decided_at, source, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.conversation_id,
            row.message_id,
            row.text,
            row.participants,
            row.decided_at,
            row.source,
            row.created_at
        ],
    )?;
    Ok(row)
}

pub fn create_decision(db: &Db, d: &NewDecision) -> Result<Decision, String> {
    map_err(db.with_conn(|conn| create_decision_conn(conn, d)))
}

fn get_decision_conn(conn: &Connection, id: &str) -> CResult<Option<Decision>> {
    Ok(conn
        .query_row(
            &format!("SELECT {DECISION_COLS} FROM decisions WHERE id = ?"),
            params![id],
            decision_from_row,
        )
        .optional()?)
}

pub fn get_decision(db: &Db, id: &str) -> Result<Option<Decision>, String> {
    map_err(db.with_conn(|conn| get_decision_conn(conn, id)))
}

pub fn list_decisions(db: &Db, conv_id: &str, q: &str) -> Result<Vec<Decision>, String> {
    map_err(db.with_conn(|conn| {
        let mut sql = format!("SELECT {DECISION_COLS} FROM decisions WHERE conversation_id = ?");
        let mut args: Vec<String> = vec![conv_id.to_string()];
        if !q.is_empty() {
            sql += " AND text LIKE ? ESCAPE '\\'";
            args.push(format!("%{}%", like_escape(q)));
        }
        sql += " ORDER BY decided_at DESC, created_at DESC";
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), decision_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }))
}

#[derive(Clone, Debug, Default)]
pub struct DecisionPatch {
    pub text: Option<String>,
    pub participants: Option<Vec<String>>,
    pub decided_at: Option<String>,
}

pub fn patch_decision(
    db: &Db,
    id: &str,
    patch: &DecisionPatch,
) -> Result<Option<Decision>, String> {
    map_err(db.with_conn(|conn| {
        let cur = match get_decision_conn(conn, id)? {
            Some(d) => d,
            None => return Ok(None),
        };
        let mut next = cur;
        if let Some(text) = &patch.text {
            let t = js_slice(js_trim(text), 500);
            if t.is_empty() {
                return err("Give the decision some text.");
            }
            next.text = t;
        }
        if let Some(participants) = &patch.participants {
            let kept: Vec<String> = dedupe(participants)
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
            next.participants =
                serde_json::to_string(&kept).unwrap_or_else(|_| "[]".into());
        }
        if let Some(raw) = &patch.decided_at {
            match parse_iso_millis(raw).and_then(crate::tz::iso_from_millis) {
                Some(iso) => next.decided_at = iso,
                None => return err("That decision date doesn't parse."),
            }
        }
        conn.execute(
            "UPDATE decisions SET text = ?, participants = ?, decided_at = ? WHERE id = ?",
            params![next.text, next.participants, next.decided_at, id],
        )?;
        get_decision_conn(conn, id)
    }))
}

pub fn delete_decision(db: &Db, id: &str) -> Result<bool, String> {
    map_err(db.with_conn(|conn| {
        Ok(conn.execute("DELETE FROM decisions WHERE id = ?", params![id])? > 0)
    }))
}

pub fn list_all_decisions(
    db: &Db,
    q: &str,
    include_archived: bool,
) -> Result<Vec<GlobalDecision>, String> {
    map_err(db.with_conn(|conn| {
        let cols = DECISION_COLS
            .split(", ")
            .map(|c| format!("d.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut sql = format!(
            "SELECT {cols}, conv.archived AS archived, \
               COALESCE(NULLIF(conv.name, ''), (SELECT co.name FROM contacts co JOIN members m ON m.contact_id = co.id WHERE m.conversation_id = conv.id ORDER BY co.name LIMIT 1), 'Conversation') AS conversation_title \
             FROM decisions d JOIN conversations conv ON conv.id = d.conversation_id"
        );
        let mut args: Vec<String> = Vec::new();
        if !include_archived {
            sql += " WHERE conv.archived = 0";
        }
        if !q.is_empty() {
            let like = format!("%{}%", like_escape(q));
            sql += if include_archived { " WHERE " } else { " AND " };
            sql += "(d.text LIKE ? ESCAPE '\\' OR d.participants LIKE ? ESCAPE '\\')";
            args.push(like.clone());
            args.push(like);
        }
        sql += " ORDER BY d.decided_at DESC, d.created_at DESC";
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
            Ok(GlobalDecision {
                decision: decision_from_row(row)?,
                archived: row.get(8)?,
                conversation_title: row.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }))
}

// ---------- suggestions ----------

#[derive(Clone, Debug, Default)]
pub struct NewSuggestion {
    pub conversation_id: String,
    pub message_id: String,
    pub class_: String,
    pub reason: String,
    pub due_date: Option<String>,
    pub due_time: Option<String>,
}

fn create_suggestion_conn(
    conn: &Connection,
    s: &NewSuggestion,
) -> CResult<Option<Suggestion>> {
    // Idempotent: one suggestion per message per class.
    let dup: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM suggestions WHERE message_id = ? AND class = ? LIMIT 1",
            params![s.message_id, s.class_],
            |r| r.get(0),
        )
        .optional()?;
    if dup.is_some() {
        return Ok(None);
    }
    let row = Suggestion {
        id: uid(),
        conversation_id: s.conversation_id.clone(),
        message_id: s.message_id.clone(),
        class_: s.class_.clone(),
        reason: js_slice(&s.reason, 500),
        due_date: s.due_date.clone().unwrap_or_default(),
        due_time: s.due_time.clone().unwrap_or_default(),
        created_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO suggestions \
         (id, conversation_id, message_id, class, reason, due_date, due_time, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.conversation_id,
            row.message_id,
            row.class_,
            row.reason,
            row.due_date,
            row.due_time,
            row.created_at
        ],
    )?;
    Ok(Some(row))
}

pub fn create_suggestion(
    db: &Db,
    s: &NewSuggestion,
) -> Result<Option<Suggestion>, String> {
    map_err(db.with_conn(|conn| create_suggestion_conn(conn, s)))
}

fn get_suggestion_conn(conn: &Connection, id: &str) -> CResult<Option<Suggestion>> {
    Ok(conn
        .query_row(
            &format!("SELECT {SUGGESTION_COLS} FROM suggestions WHERE id = ?"),
            params![id],
            suggestion_from_row,
        )
        .optional()?)
}

pub fn get_suggestion(db: &Db, id: &str) -> Result<Option<Suggestion>, String> {
    map_err(db.with_conn(|conn| get_suggestion_conn(conn, id)))
}

pub fn list_suggestions(
    db: &Db,
    conv_id: &str,
) -> Result<Vec<SuggestionWithMessage>, String> {
    map_err(db.with_conn(|conn| {
        let cols = SUGGESTION_COLS
            .split(", ")
            .map(|c| format!("s.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut stmt = conn.prepare(&format!(
            "SELECT {cols}, m.body AS body, m.direction AS direction \
             FROM suggestions s LEFT JOIN messages m ON m.id = s.message_id \
             WHERE s.conversation_id = ? ORDER BY s.created_at DESC"
        ))?;
        let rows = stmt.query_map(params![conv_id], |row| {
            Ok(SuggestionWithMessage {
                suggestion: suggestion_from_row(row)?,
                body: row.get(8)?,
                direction: row.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }))
}

fn delete_suggestion_conn(conn: &Connection, id: &str) -> CResult<()> {
    conn.execute("DELETE FROM suggestions WHERE id = ?", params![id])?;
    Ok(())
}

pub fn delete_suggestion(db: &Db, id: &str) -> Result<(), String> {
    map_err(db.with_conn(|conn| delete_suggestion_conn(conn, id)))
}

/// Drop suggestions older than 7 days. Returns the number removed.
pub fn sweep_expired_suggestions(db: &Db) -> Result<i64, String> {
    let cutoff = crate::db::iso_from_millis(now_millis() - 7 * 86_400_000);
    map_err(db.with_conn(|conn| {
        Ok(conn.execute(
            "DELETE FROM suggestions WHERE created_at < ?",
            params![cutoff],
        )? as i64)
    }))
}

// ---------- deterministic heuristics ----------

// [regex, anchor label, strong]. Weak verbs ("let me", "i can") only reach
// the suggestion bar with a date token or a learned-pattern boost —
// "let me know what you think" is not a promise.
const COMMIT_VERBS: &[(&str, &str, bool)] = &[
    (r"\bi'?ll\s+take\s+care\s+of\b", "i'll take care of", true),
    (r"\bi'?ll\s+promise\s+to\b", "i promise to", true),
    (r"\b(i'?ll|i\s+will)\s+send\b", "i'll send", true),
    (r"\b(i'?ll|i\s+will)\s+get\b", "i'll get", true),
    (r"\b(i'?ll|i\s+will)\s+call\b", "i'll call", true),
    (r"\b(i'?ll|i\s+will)\s+book\b", "i'll book", true),
    (r"\b(i'?ll|i\s+will)\s+confirm\b", "i'll confirm", true),
    (r"\b(i'?ll|i\s+will)\s+handle\b", "i'll handle", true),
    (r"\b(i'?ll|i\s+will)\b", "i'll", true),
    (r"\bi\s+promise\s+to\b", "i promise to", true),
    (r"\blet\s+me\b", "let me", false),
    (r"\bleave\s+it\s+with\s+me\b", "leave it with me", true),
    (r"\bi\s+owe\s+you\b", "i owe you", true),
    (r"\bi\s+can\b", "i can", false),
];

const DECISION_PHRASES: &[(&str, &str)] = &[
    (r"\bwe'?re\s+going\s+with\b", "we're going with"),
    (r"\bit'?s\s+decided\b", "it's decided"),
    (r"\bwe\s+agreed\b", "we agreed"),
    (r"\bwe\s+decided\b", "we decided"),
    (r"\bfinal\s+decision\b", "final decision"),
    (r"\bdecision\s*:", "decision:"),
    (r"\bsettled\b", "settled"),
    (r"\bconfirmed\b", "confirmed"),
    (r"\blocked\s+in\b", "locked in"),
    (r"\bagreed\b", "agreed"),
];

const DATE_TOKEN: &str = r"\b(tomorrow|today|tonight|next\s+week|in\s+\d+\s+days?|by\s+(monday|tuesday|wednesday|thursday|friday|saturday|sunday)|on\s+\w+\s+\d{1,2}|by\s+\d{1,2}\s*(am|pm)?)\b";
const TIME_TOKEN: &str =
    r"\b(\d{1,2}\s*(am|pm)|\d{1,2}:\d{2}|noon|midnight|morning|afternoon|evening)\b";
const AGREEMENT_TOKEN: &str =
    r"\b(yes|perfect|sounds good|works for me|agreed|love it|do it)\b";

fn rx(pattern: &str) -> re::Regex {
    re::Regex::new(pattern, true, false)
}

/// Strip quote-reply blocks before analysis.
pub fn strip_quotes(body: &str) -> String {
    let quote_line = re::Regex::new(r"^\s*>", false, false);
    let kept: Vec<&str> = body
        .split('\n')
        .filter(|l| !quote_line.is_match(l))
        .collect();
    let joined = kept.join("\n");
    let separators = re::Regex::new(r"^(-{2,}.*|_{2,})\s*$", false, true);
    js_trim(&separators.replace_all(&joined, "")).to_string()
}

/// Exclusion checks: too short, URL-only, or a bare question.
fn excluded(body: &str, has_commit_verb: bool) -> bool {
    let t = js_trim(body);
    if js_len(t) < 10 {
        return true;
    }
    if re::Regex::new(r"^\s*https?://\S+\s*$", false, false).is_match(t) {
        return true;
    }
    if re::Regex::new(r"\?\s*$", false, false).is_match(t) && !has_commit_verb {
        return true;
    }
    false
}

#[derive(Clone, Debug, PartialEq)]
pub struct ExtractedDue {
    pub due_date: String,
    pub due_time: String,
    pub matched: String,
}

/// Extract a due date/time from free text. Returns local calendar values.
/// Times are only extracted when explicitly stated — never guessed.
pub fn extract_due(text: &str) -> ExtractedDue {
    let empty = ExtractedDue {
        due_date: String::new(),
        due_time: String::new(),
        matched: String::new(),
    };
    let parsed = match parse_date_time(text, None) {
        Some(p) if !p.matched_text.is_empty() => p,
        _ => return empty,
    };
    let start = match parse_iso_millis(&parsed.start) {
        Some(t) => t,
        None => return empty,
    };
    let (y, m, d, h, mi, ..) = local_zone().local_parts(start);
    // A time counts as explicit only when the matched text carries a time token.
    let due_time = if rx(TIME_TOKEN).is_match(&parsed.matched_text) {
        format!("{h:02}:{mi:02}")
    } else {
        String::new()
    };
    ExtractedDue {
        due_date: fmt_day(y, m, d),
        due_time,
        matched: parsed.matched_text,
    }
}

// ---------- adaptive learning loop ----------

/// Expand common contractions so templates and anchor phrases are stable.
fn expand_contractions(s: &str) -> String {
    let mut out = s.to_string();
    for (pattern, repl) in [
        (r"\bi'll\b", " i will "),
        (r"\bit's\b", " it is "),
        (r"\bwe're\b", " we are "),
        (r"\bn't\b", " not "),
        (r"\b've\b", " have "),
        (r"\b'd\b", " would "),
        (r"\b'm\b", " am "),
        (r"\b're\b", " are "),
    ] {
        out = re::Regex::new(pattern, false, false).replace_all(&out, repl);
    }
    out
}

/// Derive a templated n-gram signature from a message. Never stores raw text:
/// dates/times → {WHEN}, numbers → {NUM}, contact names and quoted spans → {X}.
///
/// The core is verb-led: the heuristic verb/decision phrase (or the message
/// start when there is none) plus placeholders for everything else. The only
/// literal words ever kept are the anchor phrase itself and a small closed
/// list of pronouns/demonstratives — no content words, names, dates, or
/// numbers survive, so a signature can never reconstruct the message.
///
/// Example: "I'll send the contract tomorrow, Danyetta"
///   → "i will send {X} {WHEN}"
pub fn derive_signature(text: &str, contact_names: &[String]) -> String {
    // ZZ sentinels survive the punctuation strip below, then map back to
    // placeholders — so braces never pass through the strip step.
    let mut s = format!(" {} ", expand_contractions(&text.to_lowercase()));
    // Dates/times → sentinel: prefer the real parser's matched span, then fall
    // back to bare date words it may have missed.
    if let Some(parsed) = parse_date_time(text, None) {
        if !parsed.matched_text.is_empty() {
            let needle = parsed.matched_text.to_lowercase();
            if let Some(idx) = s.find(&needle) {
                s = format!(
                    "{} zzwhenzz {}",
                    &s[..idx],
                    &s[idx + needle.len()..]
                );
            }
        }
    }
    s = re::Regex::new(
        r"\b(today|tonight|tomorrow|day after tomorrow|next week|this week|monday|tuesday|wednesday|thursday|friday|saturday|sunday|january|february|march|april|june|july|august|september|october|november|december)\b",
        false,
        false,
    )
    .replace_all(&s, " zzwhenzz ");
    s = re::Regex::new(r"\b\d+(\.\d+)?\b", false, false).replace_all(&s, " zznumzz ");
    // Quoted spans and contact names → {X} (longest names first).
    s = re::Regex::new(r#""[^"]*"|'[^']*'"#, false, false).replace_all(&s, " zzxxzz ");
    let mut names: Vec<&String> = contact_names.iter().collect();
    names.sort_by(|a, b| js_len(b).cmp(&js_len(a)));
    for n in names {
        let nn = js_trim(n).to_lowercase();
        if js_len(&nn) < 2 {
            continue;
        }
        s = s.replace(&nn, " zzxxzz ");
    }
    let stripped = re::Regex::new(r"[^a-z0-9 ]", false, false).replace_all(&s, " ");
    let tokens: Vec<String> = stripped
        .split(' ')
        .filter(|t| !t.is_empty())
        .map(|t| match t {
            "zzwhenzz" => "{WHEN}".to_string(),
            "zznumzz" => "{NUM}".to_string(),
            "zzxxzz" => "{X}".to_string(),
            other => other.to_string(),
        })
        .collect();
    if tokens.is_empty() {
        return String::new();
    }
    // Anchor: earliest heuristic verb/decision phrase, else the message start.
    // Labels are contraction-expanded to match the normalized text above.
    let mut anchor_at = 0usize;
    let mut anchor_len = 1usize;
    let joined = format!(" {} ", tokens.join(" "));
    let mut phrases: Vec<String> = COMMIT_VERBS
        .iter()
        .map(|(_, label, _)| *label)
        .chain(DECISION_PHRASES.iter().map(|(_, label)| *label))
        .map(|label| {
            let expanded = expand_contractions(label);
            let collapsed =
                re::Regex::new(r"\s+", false, false).replace_all(&expanded, " ");
            js_trim(&collapsed).to_string()
        })
        .collect();
    phrases.sort_by(|a, b| js_len(b).cmp(&js_len(a)));
    // Earliest phrase wins; ties (same start) resolve to the longest phrase
    // because `phrases` is sorted longest-first.
    let mut found = false;
    for ph in &phrases {
        let needle = format!(" {ph} ");
        let i = match joined.find(&needle) {
            Some(i) => i,
            None => continue,
        };
        let at = js_trim(&joined[..i])
            .split(|c: char| re::is_space(c))
            .filter(|t| !t.is_empty())
            .count();
        if !found || at < anchor_at {
            found = true;
            anchor_at = at;
            anchor_len = ph.split(' ').count();
        }
    }
    // When nothing matched, anchor_at stays 0 and anchor_len 1 (message start).
    let is_ph = |t: &str| matches!(t, "{WHEN}" | "{NUM}" | "{X}");
    // Closed literal list: pronouns and demonstratives only. Everything else
    // generalizes to {X}, so no content word ever lands in the store.
    const LITERAL_OK: &[&str] = &[
        "me", "you", "him", "her", "us", "them", "it", "my", "your", "his", "its",
        "our", "their", "this", "that", "these", "those", "here", "there",
    ];
    let mut core: Vec<String> = Vec::new();
    let mut i = anchor_at;
    while i < tokens.len() && core.len() < 6 {
        let t = &tokens[i];
        let in_anchor = i < anchor_at + anchor_len;
        if in_anchor {
            core.push(t.clone());
        } else if is_ph(t) {
            if !core.contains(t) {
                core.push(t.clone());
            }
        } else if LITERAL_OK.contains(&t.as_str()) {
            core.push(t.clone());
        } else if core.last().map(|s| s.as_str()) != Some("{X}") {
            core.push("{X}".to_string());
        }
        i += 1;
    }
    // Placeholders seen past the core window still join, deduped.
    let mut j = anchor_at + core.len();
    while j < tokens.len() {
        let t = &tokens[j];
        if is_ph(t) && !core.contains(t) {
            core.push(t.clone());
        }
        j += 1;
    }
    js_trim(&core.join(" ")).to_string()
}

const DAY_MS: i64 = 86_400_000;

/// Decayed pattern weight. Signals older than 90 days count at half weight per
/// full 90-day bucket since last_seen (recomputed lazily on read):
///   score = laplace(confirms, dismissals) × 0.5^buckets
/// where laplace = (c+1)/(c+d+2). The decay multiplies the smoothed weight so a
/// pattern untouched for >180 days scores at most a quarter of its fresh
/// weight — old phrasings must earn their suggestions again.
pub fn pattern_score(p: &Pattern, now_ms: i64) -> f64 {
    let buckets = match parse_iso_millis(&p.last_seen) {
        Some(last) => ((now_ms - last).div_euclid(90 * DAY_MS)).max(0),
        None => 0,
    };
    let w = (p.confirms + 1) as f64 / (p.confirms + p.dismissals + 2) as f64;
    w * 0.5f64.powi(buckets as i32)
}

fn get_pattern_conn(
    conn: &Connection,
    pattern: &str,
    cls: &str,
    scope: &str,
) -> CResult<Option<Pattern>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {PATTERN_COLS} FROM language_patterns WHERE pattern = ? AND class = ? AND scope = ?"
            ),
            params![pattern, cls, scope],
            pattern_from_row,
        )
        .optional()?)
}

fn upsert_pattern_conn(
    conn: &Connection,
    pattern: &str,
    cls: &str,
    scope: &str,
    kind: &str,
) -> CResult<Pattern> {
    let cur = get_pattern_conn(conn, pattern, cls, scope)?;
    let cur = match cur {
        None => {
            let row = Pattern {
                pattern: pattern.to_string(),
                class_: cls.to_string(),
                scope: scope.to_string(),
                confirms: if kind == "confirm" { 1 } else { 0 },
                dismissals: if kind == "dismiss" { 1 } else { 0 },
                // A single first dismissal can't retire a brand-new pattern.
                retired: String::new(),
                first_seen: now_iso(),
                last_seen: now_iso(),
            };
            conn.execute(
                "INSERT INTO language_patterns \
                 (pattern, class, scope, confirms, dismissals, retired, first_seen, last_seen) \
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    row.pattern,
                    row.class_,
                    row.scope,
                    row.confirms,
                    row.dismissals,
                    row.retired,
                    row.first_seen,
                    row.last_seen
                ],
            )?;
            return Ok(get_pattern_conn(conn, pattern, cls, scope)?.expect("just inserted"));
        }
        Some(c) => c,
    };
    let confirms = cur.confirms + if kind == "confirm" { 1 } else { 0 };
    let dismissals = cur.dismissals + if kind == "dismiss" { 1 } else { 0 };
    let mut retired = cur.retired.clone();
    if kind == "dismiss" && dismissals >= 3 && retired.is_empty() {
        retired = now_iso(); // ≥3 dismissals retires the pattern
    } else if kind == "confirm" && !retired.is_empty() && confirms >= 6 {
        // Retired patterns need double the confirms (≥6) to return.
        retired = String::new();
    }
    conn.execute(
        "UPDATE language_patterns SET confirms = ?, dismissals = ?, retired = ?, last_seen = ? WHERE pattern = ? AND class = ? AND scope = ?",
        params![confirms, dismissals, retired, now_iso(), pattern, cls, scope],
    )?;
    Ok(get_pattern_conn(conn, pattern, cls, scope)?.expect("just updated"))
}

/// Promote a phrasing to the global fallback once ≥2 conversations confirm it.
fn maybe_promote_global_conn(conn: &Connection, pattern: &str, cls: &str) -> CResult<()> {
    let mut stmt = conn.prepare(
        "SELECT scope, confirms, dismissals FROM language_patterns WHERE pattern = ? AND class = ? AND scope != ''",
    )?;
    let rows = stmt.query_map(params![pattern, cls], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut scoped: Vec<(String, i64, i64)> = Vec::new();
    for r in rows {
        scoped.push(r?);
    }
    drop(stmt);
    let with_confirms: Vec<&(String, i64, i64)> =
        scoped.iter().filter(|r| r.1 > 0).collect();
    if with_confirms.len() < 2 {
        return Ok(());
    }
    let confirms: i64 = with_confirms.iter().map(|r| r.1).sum();
    let dismissals: i64 = scoped.iter().map(|r| r.2).sum();
    match get_pattern_conn(conn, pattern, cls, "")? {
        None => {
            conn.execute(
                "INSERT INTO language_patterns \
                 (pattern, class, scope, confirms, dismissals, retired, first_seen, last_seen) \
                 VALUES (?, ?, '', ?, ?, '', ?, ?)",
                params![pattern, cls, confirms, dismissals, now_iso(), now_iso()],
            )?;
        }
        Some(cur) => {
            let mut retired = cur.retired;
            if dismissals >= 3 && retired.is_empty() {
                retired = now_iso();
            }
            conn.execute(
                "UPDATE language_patterns SET confirms = ?, dismissals = ?, retired = ?, last_seen = ? WHERE pattern = ? AND class = ? AND scope = ''",
                params![confirms, dismissals, retired, now_iso(), pattern, cls],
            )?;
        }
    }
    Ok(())
}

fn record_feedback_conn(
    conn: &Connection,
    text: &str,
    cls: &str,
    conversation_id: &str,
    contact_names: &[String],
    kind: &str,
) -> CResult<String> {
    let sig = derive_signature(text, contact_names);
    if sig.is_empty() {
        return Ok(String::new());
    }
    upsert_pattern_conn(conn, &sig, cls, conversation_id, kind)?;
    if kind == "confirm" {
        maybe_promote_global_conn(conn, &sig, cls)?;
    } else {
        // Keep the global aggregate honest after a dismissal too.
        if get_pattern_conn(conn, &sig, cls, "")?.is_some() {
            maybe_promote_global_conn(conn, &sig, cls)?;
        }
    }
    Ok(sig)
}

/// Record a labeled signal for a message: confirm (+1) or dismissal (+1) on
/// the message's derived signature, scoped to the conversation, plus the
/// shared-phrasing global promotion. `cls` is "commitment" | "decision",
/// `kind` is "confirm" | "dismiss".
pub fn record_feedback(
    db: &Db,
    text: &str,
    cls: &str,
    conversation_id: &str,
    contact_names: &[String],
    kind: &str,
) -> Result<String, String> {
    map_err(db.with_conn(|conn| {
        record_feedback_conn(conn, text, cls, conversation_id, contact_names, kind)
    }))
}

// ---------- message analysis ----------

#[derive(Clone, Debug, PartialEq)]
pub struct Analysis {
    /// "commitment" | "decision"
    pub class_: String,
    pub reason: String,
    pub due_date: String,
    pub due_time: String,
    pub matched: String,
}

#[derive(Clone, Debug, Default)]
pub struct RecentMessage {
    pub direction: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Default)]
pub struct AnalysisCtx {
    pub conversation_id: String,
    pub conversation_name: String,
    /// "in" | "out"
    pub direction: String,
    pub member_names: Vec<String>,
    /// Contacts in the conversation (excludes the user).
    pub member_count: usize,
    pub recent_messages: Vec<RecentMessage>,
}

struct Prepared {
    clean: String,
    verb_hit: Option<(&'static str, bool)>,
    sig: String,
}

/// Strip quotes, run the exclusion checks, derive the signature. `None`
/// means excluded before any pattern lookup.
fn analyze_prepare(body: &str, ctx: &AnalysisCtx) -> Option<Prepared> {
    let clean = strip_quotes(body);
    // Pre-scan for a commitment verb so ?-questions with one still pass.
    let verb_hit = COMMIT_VERBS
        .iter()
        .find(|(pattern, _, _)| rx(pattern).is_match(&clean))
        .map(|(_, label, strong)| (*label, *strong));
    if excluded(&clean, verb_hit.is_some()) {
        return None;
    }
    let sig = derive_signature(&clean, &ctx.member_names);
    Some(Prepared {
        clean,
        verb_hit,
        sig,
    })
}

fn pattern_rows_conn(
    conn: &Connection,
    sig: &str,
    conversation_id: &str,
) -> CResult<Vec<Pattern>> {
    if sig.is_empty() {
        return Ok(Vec::new());
    }
    let mut stmt = conn.prepare(&format!(
        "SELECT {PATTERN_COLS} FROM language_patterns WHERE pattern = ? AND class IN ('commitment','decision') AND (scope = ? OR scope = '')"
    ))?;
    let rows = stmt.query_map(params![sig, conversation_id], pattern_from_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn analyze_finish(prep: &Prepared, ctx: &AnalysisCtx, rows: &[Pattern]) -> Option<Analysis> {
    let clean = &prep.clean;
    // Learned patterns, evaluated before the heuristics: a pattern with ≥3
    // confirms and a fresh-enough score suggests independently of any verb.
    // Scoped patterns win; the global fallback applies only when no scoped
    // pattern covers this signature in this conversation.
    let scoped_cover = rows.iter().any(|p| p.scope == ctx.conversation_id);
    let firing: Vec<&Pattern> = rows
        .iter()
        .filter(|p| {
            p.retired.is_empty()
                && (p.scope == ctx.conversation_id
                    || (p.scope.is_empty() && !scoped_cover))
        })
        .collect();
    let now = now_millis();
    let mut best: Option<&Pattern> = None;
    for p in &firing {
        if best.map(|b| pattern_score(p, now) > pattern_score(b, now)).unwrap_or(true) {
            best = Some(p);
        }
    }
    // Independent learned suggestion: ≥3 confirms, fresh score, not retired.
    let learned: Option<&Pattern> = firing
        .iter()
        .copied()
        .find(|p| p.confirms >= 3 && pattern_score(p, now) >= 0.75);

    let mut cls: Option<&str> = None;
    let mut matched = String::new();
    let mut base = 0.0f64;
    let dec_hit = DECISION_PHRASES
        .iter()
        .find(|(pattern, _)| rx(pattern).is_match(clean))
        .map(|(_, label)| *label);
    if let Some((label, strong)) = prep.verb_hit {
        cls = Some("commitment");
        matched = label.to_string();
        // Weak verbs ("let me", "i can") need a date token to reach the bar alone.
        base = (if strong { 0.5 } else { 0.25 })
            + if rx(DATE_TOKEN).is_match(clean) { 0.25 } else { 0.0 };
    } else if let Some(label) = dec_hit {
        // Conservative on decisions: need ≥2 participants, an agreement reply,
        // or a learned decision pattern the user already validated here.
        let agreement = rx(AGREEMENT_TOKEN);
        let agreed = ctx.recent_messages.iter().any(|m| {
            m.direction != ctx.direction && agreement.is_match(&m.body)
        });
        if ctx.member_count < 2
            && !agreed
            && !learned.map(|l| l.class_ == "decision").unwrap_or(false)
        {
            return None;
        }
        cls = Some("decision");
        matched = label.to_string();
        base = 0.6;
    }
    let independent = cls.is_none() && learned.is_some();
    let cls = match cls {
        Some(c) => c.to_string(),
        None => {
            let l = learned?;
            matched = l.pattern.clone();
            l.class_.clone()
        }
    };

    // Learned boost on top of a heuristic hit.
    let mut learned_score = 0.0f64;
    for p in &firing {
        if p.class_ == cls {
            learned_score += pattern_score(p, now);
        }
    }
    if !(base + learned_score >= 0.5 || independent) {
        return None;
    }

    let (mut due_date, mut due_time) = (String::new(), String::new());
    if cls == "commitment" {
        let d = extract_due(clean);
        due_date = d.due_date;
        due_time = d.due_time;
    }
    let where_ = |p: &Pattern| -> String {
        if !p.scope.is_empty() {
            format!(
                "in {}",
                if ctx.conversation_name.is_empty() {
                    "this conversation"
                } else {
                    &ctx.conversation_name
                }
            )
        } else {
            "across conversations".to_string()
        }
    };
    let reason = if independent {
        let l = learned.expect("independent implies learned");
        format!(
            "Suggested because of your phrasing \u{201c}{}\u{201d} \u{2014} learned from your phrasing ({}\u{00d7} confirmed {})",
            l.pattern,
            l.confirms,
            where_(l)
        )
    } else {
        let mut reason = format!("Suggested because you wrote \u{201c}{matched}\u{201d}");
        if let Some(b) = best {
            if b.class_ == cls && b.confirms > 0 {
                reason += &format!(
                    " \u{2014} learned from your phrasing \u{201c}{}\u{201d} ({}\u{00d7} confirmed {})",
                    b.pattern,
                    b.confirms,
                    where_(b)
                );
            }
        }
        reason
    };
    Some(Analysis {
        class_: cls,
        reason,
        due_date,
        due_time,
        matched,
    })
}

/// Run the heuristics + learned patterns over one message. `None` = no
/// suggestion.
pub fn analyze_message(
    db: &Db,
    body: &str,
    ctx: &AnalysisCtx,
) -> Result<Option<Analysis>, String> {
    let prep = match analyze_prepare(body, ctx) {
        Some(p) => p,
        None => return Ok(None),
    };
    let rows = map_err(db.with_conn(|conn| {
        pattern_rows_conn(conn, &prep.sig, &ctx.conversation_id)
    }))?;
    Ok(analyze_finish(&prep, ctx, &rows))
}

fn member_names_conn(conn: &Connection, conv_id: &str) -> CResult<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT c.name FROM contacts c JOIN members mm ON mm.contact_id = c.id WHERE mm.conversation_id = ?",
    )?;
    let rows = stmt.query_map(params![conv_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Analyze a freshly stored message and persist a suggestion when the
/// heuristics + learned patterns fire. Never creates commitments/decisions.
pub fn track_message(db: &Db, m: &Message) -> Result<Option<Suggestion>, String> {
    map_err(db.with_conn(|conn| {
        let conv: Option<(String, i64)> = conn
            .query_row(
                "SELECT name, is_group FROM conversations WHERE id = ?",
                params![m.conversation_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (conv_name, is_group) = match conv {
            Some(c) => c,
            None => return Ok(None),
        };
        // A failed send never left the device — suggesting its text back is noise.
        if m.status == "failed" {
            return Ok(None);
        }
        // Don't re-suggest what's already suggested or already recorded.
        let exists = |sql: &str| -> CResult<bool> {
            Ok(conn
                .query_row(sql, params![m.id], |row| row.get::<_, i64>(0))
                .optional()?
                .is_some())
        };
        if exists("SELECT 1 FROM suggestions WHERE message_id = ? LIMIT 1")?
            || exists("SELECT 1 FROM commitments WHERE message_id = ? LIMIT 1")?
            || exists("SELECT 1 FROM decisions WHERE message_id = ? LIMIT 1")?
        {
            return Ok(None);
        }
        let members = member_names_conn(conn, &m.conversation_id)?;
        let mut stmt = conn.prepare(
            "SELECT direction, body, created_at FROM messages WHERE conversation_id = ? AND created_at >= datetime('now', '-1 day') ORDER BY created_at DESC LIMIT 20",
        )?;
        let rows = stmt.query_map(params![m.conversation_id], |row| {
            Ok(RecentMessage {
                direction: row.get(0)?,
                body: row.get(1)?,
                created_at: row.get(2)?,
            })
        })?;
        let mut recent = Vec::new();
        for r in rows {
            recent.push(r?);
        }
        drop(stmt);
        let title = if is_group != 0 {
            conv_name
        } else {
            members
                .first()
                .cloned()
                .unwrap_or_else(|| "Conversation".to_string())
        };
        let ctx = AnalysisCtx {
            conversation_id: m.conversation_id.clone(),
            conversation_name: title,
            direction: m.direction.clone(),
            member_count: members.len(),
            member_names: members,
            recent_messages: recent,
        };
        let prep = match analyze_prepare(&m.body, &ctx) {
            Some(p) => p,
            None => return Ok(None),
        };
        let rows = pattern_rows_conn(conn, &prep.sig, &ctx.conversation_id)?;
        let a = match analyze_finish(&prep, &ctx, &rows) {
            Some(a) => a,
            None => return Ok(None),
        };
        create_suggestion_conn(
            conn,
            &NewSuggestion {
                conversation_id: m.conversation_id.clone(),
                message_id: m.id.clone(),
                class_: a.class_,
                reason: a.reason,
                due_date: Some(a.due_date),
                due_time: Some(a.due_time),
            },
        )
    }))
}

// ---------- confirm / dismiss ----------

#[derive(Clone, Debug, Default)]
pub struct ConfirmOpts {
    pub text: Option<String>,
    pub owner: Option<String>,
    pub due_date: Option<String>,
    pub due_time: Option<String>,
    pub participants: Option<Vec<String>>,
    pub decided_at: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum Confirmed {
    Commitment(Commitment),
    Decision(Decision),
}

struct MsgRow {
    body: String,
    direction: String,
    participants: String,
}

fn get_message_row_conn(conn: &Connection, id: &str) -> CResult<Option<MsgRow>> {
    Ok(conn
        .query_row(
            "SELECT body, direction, participants FROM messages WHERE id = ?",
            params![id],
            |row| {
                Ok(MsgRow {
                    body: row.get(0)?,
                    direction: row.get(1)?,
                    participants: row.get(2)?,
                })
            },
        )
        .optional()?)
}

fn member_id_names_conn(
    conn: &Connection,
    conv_id: &str,
) -> CResult<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT c.id, c.name FROM contacts c JOIN members mm ON mm.contact_id = c.id WHERE mm.conversation_id = ?",
    )?;
    let rows = stmt.query_map(params![conv_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Best-effort owner for an inbound commitment: the sender when identifiable.
fn member_owner(msg: &MsgRow, members: &[(String, String)]) -> String {
    // TS: JSON.parse(participants || "[]"), then parts.includes(member.id) —
    // an array membership test, or a substring test when the JSON was a
    // string; anything else throws into the catch.
    let raw = if msg.participants.is_empty() {
        "[]"
    } else {
        &msg.participants
    };
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(raw) {
        let hit = members.iter().find(|(id, _)| match &v {
            serde_json::Value::Array(items) => items
                .iter()
                .any(|it| it.as_str() == Some(id.as_str())),
            serde_json::Value::String(s) => s.contains(id.as_str()),
            _ => false,
        });
        if let Some((id, _)) = hit {
            return id.clone();
        }
    }
    members
        .first()
        .map(|(id, _)| id.clone())
        .unwrap_or_else(|| "me".to_string())
}

/// Confirm a suggestion: create the record and teach the pattern loop.
pub fn confirm_suggestion(
    db: &Db,
    id: &str,
    opts: &ConfirmOpts,
) -> Result<Confirmed, String> {
    map_err(db.with_conn(|conn| {
        let s = match get_suggestion_conn(conn, id)? {
            Some(s) => s,
            None => return err("Suggestion not found."),
        };
        let msg = get_message_row_conn(conn, &s.message_id)?;
        let members = member_id_names_conn(conn, &s.conversation_id)?;
        let names: Vec<String> = members.iter().map(|(_, n)| n.clone()).collect();
        // Feedback first: the message's signature earns a confirm.
        if let Some(msg) = &msg {
            let text = if msg.body.is_empty() {
                s.reason.clone()
            } else {
                msg.body.clone()
            };
            record_feedback_conn(
                conn,
                &text,
                &s.class_,
                &s.conversation_id,
                &names,
                "confirm",
            )?;
        }
        let text = js_slice(
            opts.text
                .as_deref()
                .unwrap_or_else(|| msg.as_ref().map(|m| m.body.as_str()).unwrap_or("")),
            500,
        );
        let rec = if s.class_ == "decision" {
            let participants = match &opts.participants {
                Some(p) => p.clone(),
                None => {
                    let mut p = vec!["me".to_string()];
                    p.extend(members.iter().map(|(id, _)| id.clone()));
                    p
                }
            };
            Confirmed::Decision(create_decision_conn(
                conn,
                &NewDecision {
                    conversation_id: s.conversation_id.clone(),
                    message_id: Some(s.message_id.clone()),
                    text,
                    participants: Some(participants),
                    decided_at: opts.decided_at.clone(),
                    source: Some("suggested".to_string()),
                },
            )?)
        } else {
            let owner = match &opts.owner {
                Some(o) => o.clone(),
                None => match &msg {
                    Some(m) if m.direction == "in" => member_owner(m, &members),
                    _ => "me".to_string(),
                },
            };
            Confirmed::Commitment(create_commitment_conn(
                conn,
                &NewCommitment {
                    conversation_id: s.conversation_id.clone(),
                    message_id: Some(s.message_id.clone()),
                    text,
                    owner: Some(owner),
                    due_date: Some(opts.due_date.clone().unwrap_or_else(|| s.due_date.clone())),
                    due_time: Some(opts.due_time.clone().unwrap_or_else(|| s.due_time.clone())),
                    source: Some("suggested".to_string()),
                },
            )?)
        };
        delete_suggestion_conn(conn, id)?;
        Ok(rec)
    }))
}

/// Dismiss a suggestion: teach the pattern loop, then drop it.
pub fn dismiss_suggestion(db: &Db, id: &str) -> Result<(), String> {
    map_err(db.with_conn(|conn| {
        let s = match get_suggestion_conn(conn, id)? {
            Some(s) => s,
            None => return err("Suggestion not found."),
        };
        let msg = get_message_row_conn(conn, &s.message_id)?;
        let names = member_names_conn(conn, &s.conversation_id)?;
        if let Some(msg) = &msg {
            record_feedback_conn(
                conn,
                &msg.body,
                &s.class_,
                &s.conversation_id,
                &names,
                "dismiss",
            )?;
        }
        delete_suggestion_conn(conn, id)
    }))
}

/// Manual marking also teaches the loop: the user's phrasing is the signal.
pub fn teach_from_manual(
    db: &Db,
    text: &str,
    cls: &str,
    conversation_id: &str,
) -> Result<String, String> {
    map_err(db.with_conn(|conn| {
        let names = member_names_conn(conn, conversation_id)?;
        record_feedback_conn(conn, text, cls, conversation_id, &names, "confirm")
    }))
}

// ---------- export ----------

#[derive(Clone, Debug, Serialize)]
pub struct ExportJson {
    pub exported_at: String,
    pub commitments: Vec<Commitment>,
    pub decisions: Vec<Decision>,
    pub language_patterns: Vec<Pattern>,
}

pub fn export_json(db: &Db) -> Result<ExportJson, String> {
    map_err(db.with_conn(|conn| {
        let mut stmt = conn.prepare(&format!(
            "SELECT {COMMIT_COLS} FROM commitments ORDER BY created_at"
        ))?;
        let rows = stmt.query_map([], commitment_from_row)?;
        let mut commitments = Vec::new();
        for r in rows {
            commitments.push(r?);
        }
        drop(stmt);
        let mut stmt = conn.prepare(&format!(
            "SELECT {DECISION_COLS} FROM decisions ORDER BY created_at"
        ))?;
        let rows = stmt.query_map([], decision_from_row)?;
        let mut decisions = Vec::new();
        for r in rows {
            decisions.push(r?);
        }
        drop(stmt);
        // Template-level only — no raw message text is ever stored here.
        let mut stmt = conn.prepare(&format!(
            "SELECT {PATTERN_COLS} FROM language_patterns ORDER BY class, scope, pattern"
        ))?;
        let rows = stmt.query_map([], pattern_from_row)?;
        let mut language_patterns = Vec::new();
        for r in rows {
            language_patterns.push(r?);
        }
        Ok(ExportJson {
            exported_at: now_iso(),
            commitments,
            decisions,
            language_patterns,
        })
    }))
}

fn csv_cell(v: &str) -> String {
    if v.contains([',', '"', '\n']) {
        format!("\"{}\"", v.replace('"', "\"\""))
    } else {
        v.to_string()
    }
}

pub fn export_csv(db: &Db, kind: &str) -> Result<String, String> {
    map_err(db.with_conn(|conn| {
        if kind == "commitments" {
            let mut stmt = conn.prepare(&format!(
                "SELECT {COMMIT_COLS} FROM commitments ORDER BY created_at"
            ))?;
            let rows = stmt.query_map([], commitment_from_row)?;
            let head = [
                "id",
                "conversation_id",
                "message_id",
                "text",
                "owner",
                "due_date",
                "due_time",
                "status",
                "source",
                "last_nudged_at",
                "created_at",
            ];
            let mut lines = vec![head.join(",")];
            for r in rows {
                let r = r?;
                let vals = [
                    &r.id,
                    &r.conversation_id,
                    &r.message_id,
                    &r.text,
                    &r.owner,
                    &r.due_date,
                    &r.due_time,
                    &r.status,
                    &r.source,
                    &r.last_nudged_at,
                    &r.created_at,
                ];
                lines.push(
                    vals.iter()
                        .map(|v| csv_cell(v))
                        .collect::<Vec<_>>()
                        .join(","),
                );
            }
            Ok(lines.join("\n") + "\n")
        } else {
            let mut stmt = conn.prepare(&format!(
                "SELECT {DECISION_COLS} FROM decisions ORDER BY created_at"
            ))?;
            let rows = stmt.query_map([], decision_from_row)?;
            let head = [
                "id",
                "conversation_id",
                "message_id",
                "text",
                "participants",
                "decided_at",
                "source",
                "created_at",
            ];
            let mut lines = vec![head.join(",")];
            for r in rows {
                let r = r?;
                let vals = [
                    &r.id,
                    &r.conversation_id,
                    &r.message_id,
                    &r.text,
                    &r.participants,
                    &r.decided_at,
                    &r.source,
                    &r.created_at,
                ];
                lines.push(
                    vals.iter()
                        .map(|v| csv_cell(v))
                        .collect::<Vec<_>>()
                        .join(","),
                );
            }
            Ok(lines.join("\n") + "\n")
        }
    }))
}

// ---------- cascade ----------

/// Extend conversation deletion: drop its commitments, decisions,
/// suggestions, and learned patterns. (`db::delete_conversation_data`
/// already issues the same deletes inline.)
pub fn delete_commitment_data(db: &Db, conv_id: &str) -> Result<(), String> {
    map_err(db.with_conn(|conn| {
        conn.execute(
            "DELETE FROM commitments WHERE conversation_id = ?",
            params![conv_id],
        )?;
        conn.execute(
            "DELETE FROM decisions WHERE conversation_id = ?",
            params![conv_id],
        )?;
        conn.execute(
            "DELETE FROM suggestions WHERE conversation_id = ?",
            params![conv_id],
        )?;
        conn.execute(
            "DELETE FROM language_patterns WHERE scope = ?",
            params![conv_id],
        )?;
        Ok(())
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewMessage;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static N: AtomicUsize = AtomicUsize::new(0);
    fn nid(p: &str) -> String {
        format!("{p}-{}-{}", N.fetch_add(1, Ordering::Relaxed), now_millis())
    }

    fn fresh() -> Db {
        Db::open_in_memory().unwrap()
    }

    fn exec(db: &Db, sql: &str, args: &[&str]) {
        db.with_conn(|conn| {
            conn.execute(sql, params_from_iter(args.iter()))?;
            Ok(())
        })
        .unwrap();
    }

    fn query_i64(db: &Db, sql: &str, args: &[&str]) -> i64 {
        db.with_conn(|conn| {
            Ok(conn.query_row(sql, params_from_iter(args.iter()), |r| {
                r.get::<_, i64>(0)
            })?)
        })
        .unwrap()
    }

    fn mk_conv(db: &Db, id: &str, name: &str, is_group: i64) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO conversations (id, name, is_group, matrix_room_id, last_read_at, created_at) VALUES (?, ?, ?, '', '', ?)",
                params![id, name, is_group, now_iso()],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn mk_contact(db: &Db, id: &str, name: &str) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO contacts (id, name, email, gv_number, matrix_id, matrix_room_id, color, notes, photo, archived, created_at) VALUES (?, ?, '', '', '', '', '', '', '', 0, ?)",
                params![id, name, now_iso()],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn mk_member(db: &Db, conv: &str, contact: &str) {
        exec(
            db,
            "INSERT OR IGNORE INTO members (conversation_id, contact_id) VALUES (?, ?)",
            &[conv, contact],
        );
    }

    fn mk_msg(db: &Db, conv: &str, body: &str, direction: &str) -> Message {
        db.insert_message(NewMessage {
            conversation_id: conv.to_string(),
            channel: "email".to_string(),
            direction: direction.to_string(),
            body: body.to_string(),
            external_id: nid("ext"),
            ..Default::default()
        })
        .unwrap()
    }

    fn ctx_for(conv: &str, member_count: usize) -> AnalysisCtx {
        AnalysisCtx {
            conversation_id: conv.to_string(),
            conversation_name: "Shy".to_string(),
            direction: "out".to_string(),
            member_names: vec!["Shy".to_string()],
            member_count,
            recent_messages: Vec::new(),
        }
    }

    fn nc(conv: &str, text: &str) -> NewCommitment {
        NewCommitment {
            conversation_id: conv.to_string(),
            text: text.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn local_day_format_and_offset() {
        let today = local_day(0);
        assert_eq!(today.len(), 10, "{today}");
        assert!(valid_due_date(&today));
        assert_ne!(local_day(1), today);
        assert_eq!(local_day_of("not a date"), "");
        assert_eq!(local_day_of(&now_iso()), today);
    }

    #[test]
    fn commitment_crud_transitions_validation() {
        let db = fresh();
        let conv_a = nid("convA");
        let conv_b = nid("convB");
        mk_conv(&db, &conv_a, "", 0);
        mk_conv(&db, &conv_b, "", 0);
        let c = create_commitment(&db, &nc(&conv_a, "  Send the report  ")).unwrap();
        assert_eq!(c.status, "open");
        assert_eq!(c.source, "manual");
        assert_eq!(c.owner, "me");
        assert_eq!(c.text, "Send the report");
        assert_eq!(c.due_date, "");
        assert_eq!(c.last_nudged_at, "");
        let full = create_commitment(
            &db,
            &NewCommitment {
                message_id: Some("m1".into()),
                owner: Some("me".into()),
                due_date: Some(local_day(1)),
                due_time: Some("15:00".into()),
                ..nc(&conv_a, "Call Shy")
            },
        )
        .unwrap();
        assert_eq!(full.due_date, local_day(1));
        assert_eq!(full.due_time, "15:00");
        assert!(create_commitment(&db, &nc(&conv_a, "   ")).is_err());
        assert!(create_commitment(
            &db,
            &NewCommitment {
                due_date: Some("tomorrow".into()),
                ..nc(&conv_a, "xxxxx")
            }
        )
        .is_err());
        assert!(create_commitment(
            &db,
            &NewCommitment {
                due_time: Some("3pm".into()),
                ..nc(&conv_a, "xxxxx")
            }
        )
        .is_err());
        assert_eq!(
            get_commitment(&db, &c.id).unwrap().unwrap().text,
            "Send the report"
        );
        assert!(get_commitment(&db, "nope").unwrap().is_none());
        create_commitment(&db, &nc(&conv_b, "Other conversation item")).unwrap();
        assert_eq!(list_commitments(&db, &conv_a, "", "").unwrap().len(), 2);
        assert_eq!(list_commitments(&db, &conv_a, "report", "").unwrap().len(), 1);
        assert_eq!(
            list_commitments(&db, &conv_a, "", "open").unwrap().len(),
            2
        );
        let p1 = patch_commitment(
            &db,
            &c.id,
            &CommitmentPatch {
                text: Some("Send the final report".into()),
                owner: Some("contact-9".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(p1.text, "Send the final report");
        assert_eq!(p1.owner, "contact-9");
        assert!(patch_commitment(
            &db,
            &c.id,
            &CommitmentPatch {
                text: Some("  ".into()),
                ..Default::default()
            }
        )
        .is_err());
        assert!(patch_commitment(
            &db,
            &c.id,
            &CommitmentPatch {
                due_date: Some("soon".into()),
                ..Default::default()
            }
        )
        .is_err());
        // Due-date change resets the nudge stamp so the new date nudges.
        record_nudge(&db, &c.id).unwrap();
        assert_ne!(get_commitment(&db, &c.id).unwrap().unwrap().last_nudged_at, "");
        patch_commitment(
            &db,
            &c.id,
            &CommitmentPatch {
                due_date: Some(local_day(2)),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(get_commitment(&db, &c.id).unwrap().unwrap().last_nudged_at, "");
        let set_status = |s: &str| {
            patch_commitment(
                &db,
                &c.id,
                &CommitmentPatch {
                    status: Some(s.into()),
                    ..Default::default()
                },
            )
        };
        assert_eq!(set_status("done").unwrap().unwrap().status, "done");
        assert_eq!(set_status("open").unwrap().unwrap().status, "open");
        assert_eq!(set_status("dismissed").unwrap().unwrap().status, "dismissed");
        assert_eq!(set_status("open").unwrap().unwrap().status, "open");
        set_status("done").unwrap();
        let e = set_status("dismissed").unwrap_err();
        assert_eq!(e, "Can't move a commitment from done to dismissed.");
        assert!(patch_commitment(
            &db,
            "nope",
            &CommitmentPatch {
                status: Some("done".into()),
                ..Default::default()
            }
        )
        .unwrap()
        .is_none());
        let del = create_commitment(&db, &nc(&conv_a, "temporary")).unwrap();
        assert!(delete_commitment(&db, &del.id).unwrap());
        assert!(!delete_commitment(&db, &del.id).unwrap());
        assert!(get_commitment(&db, &del.id).unwrap().is_none());
    }

    #[test]
    fn decision_crud_and_timestamps() {
        let db = fresh();
        let conv_a = nid("convA");
        let conv_b = nid("convB");
        mk_conv(&db, &conv_a, "", 0);
        mk_conv(&db, &conv_b, "", 0);
        let nd = |conv: &str, text: &str| NewDecision {
            conversation_id: conv.to_string(),
            text: text.to_string(),
            ..Default::default()
        };
        let d = create_decision(&db, &nd(&conv_a, "Going with the oak finish")).unwrap();
        assert_eq!(d.participants, "[\"me\"]");
        assert_eq!(d.source, "manual");
        create_decision(
            &db,
            &NewDecision {
                participants: Some(vec!["me".into(), "c1".into(), "c1".into()]),
                ..nd(&conv_a, "Second decision")
            },
        )
        .unwrap();
        let list = list_decisions(&db, &conv_a, "").unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].text, "Second decision");
        assert_eq!(list_decisions(&db, &conv_b, "").unwrap().len(), 0);
        assert_eq!(list_decisions(&db, &conv_a, "oak").unwrap().len(), 1);
        let p = patch_decision(
            &db,
            &d.id,
            &DecisionPatch {
                text: Some("Going with walnut".into()),
                participants: Some(vec!["me".into(), "c2".into(), "c2".into()]),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(p.text, "Going with walnut");
        assert_eq!(p.participants, "[\"me\",\"c2\"]");
        assert!(patch_decision(
            &db,
            &d.id,
            &DecisionPatch {
                text: Some(" ".into()),
                ..Default::default()
            }
        )
        .is_err());
        assert!(get_decision(&db, "nope").unwrap().is_none());
        assert!(delete_decision(&db, &d.id).unwrap());
        assert!(!delete_decision(&db, &d.id).unwrap());
        // Explicit decided_at honored; unparseable rejected on create + patch.
        let d1 = create_decision(
            &db,
            &NewDecision {
                decided_at: Some("2026-09-10T14:00:00.000Z".into()),
                ..nd(&conv_a, "We ship Tuesday")
            },
        )
        .unwrap();
        assert_eq!(d1.decided_at, "2026-09-10T14:00:00.000Z");
        assert!(create_decision(
            &db,
            &NewDecision {
                decided_at: Some("not a date".into()),
                ..nd(&conv_a, "Bad date")
            }
        )
        .is_err());
        let d2 = patch_decision(
            &db,
            &d1.id,
            &DecisionPatch {
                decided_at: Some("2026-09-11T09:30:00.000Z".into()),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(d2.decided_at, "2026-09-11T09:30:00.000Z");
        assert!(patch_decision(
            &db,
            &d1.id,
            &DecisionPatch {
                decided_at: Some("garbage".into()),
                ..Default::default()
            }
        )
        .is_err());
        // Global decision search + LIKE escaping.
        create_decision(&db, &nd(&conv_a, "We migrate the database tonight")).unwrap();
        assert!(list_all_decisions(&db, "migrate", false)
            .unwrap()
            .iter()
            .any(|d| d.decision.text.contains("migrate")));
        assert_eq!(list_all_decisions(&db, "migr_te", false).unwrap().len(), 0);
    }

    #[test]
    fn due_query_and_nudge_cadence() {
        let db = fresh();
        let conv = nid("convD");
        mk_conv(&db, &conv, "", 0);
        let dated = |text: &str, off: i64| {
            create_commitment(
                &db,
                &NewCommitment {
                    due_date: Some(local_day(off)),
                    ..nc(&conv, text)
                },
            )
            .unwrap()
        };
        let over = dated("overdue", -1);
        let today = dated("today", 0);
        dated("tomorrow", 1);
        create_commitment(&db, &nc(&conv, "undated")).unwrap();
        let done = dated("done-today", 0);
        patch_commitment(
            &db,
            &done.id,
            &CommitmentPatch {
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
        let due: Vec<String> = list_due_commitments(&db)
            .unwrap()
            .into_iter()
            .map(|c| c.id)
            .collect();
        assert!(due.contains(&over.id) && due.contains(&today.id));
        assert_eq!(due.len(), 2);
        record_nudge(&db, &today.id).unwrap();
        assert!(!list_due_commitments(&db)
            .unwrap()
            .iter()
            .any(|c| c.id == today.id));
        // Yesterday's nudge doesn't suppress today's.
        let yesterday = crate::db::iso_from_millis(now_millis() - DAY_MS);
        exec(
            &db,
            "UPDATE commitments SET last_nudged_at = ? WHERE id = ?",
            &[&yesterday, &today.id],
        );
        assert!(list_due_commitments(&db)
            .unwrap()
            .iter()
            .any(|c| c.id == today.id));
    }

    #[test]
    fn export_json_and_csv() {
        let db = fresh();
        let conv = nid("convE");
        mk_conv(&db, &conv, "", 0);
        create_commitment(&db, &nc(&conv, "Say \"hi\", then go")).unwrap();
        let j = export_json(&db).unwrap();
        assert_eq!(j.commitments.len(), 1);
        assert!(j.language_patterns.is_empty());
        let csv = export_csv(&db, "commitments").unwrap();
        let lines: Vec<&str> = csv.trim_end().split('\n').collect();
        assert_eq!(
            lines[0],
            "id,conversation_id,message_id,text,owner,due_date,due_time,status,source,last_nudged_at,created_at"
        );
        assert_eq!(lines.len() - 1, j.commitments.len());
        assert!(csv.contains("\"Say \"\"hi\"\", then go\""), "{csv}");
        assert!(csv.ends_with('\n'));
        let dcsv = export_csv(&db, "decisions").unwrap();
        assert_eq!(
            dcsv.split('\n').next().unwrap(),
            "id,conversation_id,message_id,text,participants,decided_at,source,created_at"
        );
    }

    #[test]
    fn heuristics() {
        let db = fresh();
        let conv = nid("convF");
        mk_conv(&db, &conv, "", 0);
        let ctx = ctx_for(&conv, 1);
        let a = analyze_message(&db, "I'll send the contract tomorrow", &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(a.class_, "commitment");
        assert_eq!(a.due_date, local_day(1));
        assert_eq!(a.due_time, "");
        assert!(a.reason.contains("i'll send"), "{}", a.reason);
        let b = analyze_message(&db, "I'll call you at 3pm", &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(b.due_time, "15:00");
        let c = analyze_message(&db, "I'll send it sometime", &ctx).unwrap();
        assert!(c.is_none() || c.unwrap().due_date.is_empty());
        assert!(analyze_message(&db, "The contract is attached", &ctx)
            .unwrap()
            .is_none());
        assert!(analyze_message(&db, "https://example.com/report.pdf", &ctx)
            .unwrap()
            .is_none());
        assert!(analyze_message(&db, "ok", &ctx).unwrap().is_none());
        assert!(analyze_message(&db, "Can you send the report?", &ctx)
            .unwrap()
            .is_none());
        assert!(analyze_message(&db, "Let me know what you think", &ctx)
            .unwrap()
            .is_none());
        let weak = analyze_message(&db, "Let me send it tomorrow", &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(weak.class_, "commitment");
        assert!(analyze_message(
            &db,
            "> I'll send the contract tomorrow\n\nSounds good",
            &ctx
        )
        .unwrap()
        .is_none());
        assert!(analyze_message(&db, "> I'll handle the catering", &ctx)
            .unwrap()
            .is_none());
        assert_eq!(strip_quotes("> hi\nreal line"), "real line");
        // Decisions: conservative.
        let grp = ctx_for(&conv, 2);
        let d1 = analyze_message(
            &db,
            "It's decided, we're going with the oak finish",
            &grp,
        )
        .unwrap()
        .unwrap();
        assert_eq!(d1.class_, "decision");
        assert_eq!(d1.due_date, "");
        assert!(analyze_message(&db, "It's decided, we're going with oak", &ctx)
            .unwrap()
            .is_none());
        let mut agreed_ctx = ctx_for(&conv, 1);
        agreed_ctx.recent_messages = vec![RecentMessage {
            direction: "in".into(),
            body: "sounds good, do it".into(),
            created_at: now_iso(),
        }];
        let agreed =
            analyze_message(&db, "It's decided, we're going with oak", &agreed_ctx)
                .unwrap()
                .unwrap();
        assert_eq!(agreed.class_, "decision");
        // extractDue: explicit vs guessed.
        let e1 = extract_due("Call me tomorrow at 3pm");
        assert_eq!(e1.due_date, local_day(1));
        assert_eq!(e1.due_time, "15:00");
        let e2 = extract_due("Call me tomorrow");
        assert_eq!(e2.due_date, local_day(1));
        assert_eq!(e2.due_time, "");
        assert_eq!(extract_due("just saying hi").due_date, "");
    }

    #[test]
    fn learning_loop() {
        let db = fresh();
        let conv = nid("convG");
        let other = nid("convG2");
        mk_conv(&db, &conv, "", 0);
        mk_conv(&db, &other, "", 0);
        let sig = derive_signature(
            "I'll send the contract tomorrow, Danyetta",
            &["Danyetta".to_string()],
        );
        assert_eq!(sig, "i will send {X} {WHEN}");
        let priv_sig = derive_signature("Call me at 555-1234 tomorrow", &[]);
        assert!(!priv_sig.chars().any(|c| c.is_ascii_digit()), "{priv_sig}");
        assert!(priv_sig.contains("{NUM}") && priv_sig.contains("{WHEN}"));
        assert!(!sig.contains("danyetta") && !sig.contains("contract"));
        assert_eq!(derive_signature("count me in", &[]), "count me {X}");
        assert_eq!(derive_signature("   ", &[]), "");
        // Scoring: laplace + 90-day half-life decay.
        let now = now_millis();
        let fresh_p = Pattern {
            pattern: "p".into(),
            class_: "commitment".into(),
            scope: conv.clone(),
            confirms: 3,
            dismissals: 0,
            retired: String::new(),
            first_seen: String::new(),
            last_seen: crate::db::iso_from_millis(now),
        };
        assert!((pattern_score(&fresh_p, now) - 0.8).abs() < 1e-9);
        let aged = |days: i64| Pattern {
            last_seen: crate::db::iso_from_millis(now - days * DAY_MS),
            ..fresh_p.clone()
        };
        assert!((pattern_score(&aged(100), now) - 0.4).abs() < 1e-9);
        assert!((pattern_score(&aged(200), now) - 0.2).abs() < 1e-9);
        assert!((pattern_score(&aged(10), now) - 0.8).abs() < 1e-9);
        // Feedback: confirms.
        for _ in 0..3 {
            record_feedback(&db, "count me in", "commitment", &conv, &[], "confirm")
                .unwrap();
        }
        assert_eq!(
            query_i64(
                &db,
                "SELECT confirms FROM language_patterns WHERE scope = ?",
                &[&conv]
            ),
            3
        );
        let learned = analyze_message(&db, "count me in", &ctx_for(&conv, 1))
            .unwrap()
            .unwrap();
        assert_eq!(learned.class_, "commitment");
        assert!(learned.reason.contains("learned from your phrasing"));
        assert!(learned.reason.contains("count me {X}"));
        assert!(analyze_message(&db, "count me in", &ctx_for(&other, 1))
            .unwrap()
            .is_none());
        // 2 confirms is not enough to suggest alone.
        for _ in 0..2 {
            record_feedback(&db, "you got it", "commitment", &other, &[], "confirm")
                .unwrap();
        }
        assert!(analyze_message(&db, "you got it", &ctx_for(&other, 1))
            .unwrap()
            .is_none());
        // Dismissals retire at 3; revive needs 6 confirms.
        let rc = nid("convR");
        mk_conv(&db, &rc, "", 0);
        let fb = |kind: &str| {
            record_feedback(&db, "noted with thanks", "commitment", &rc, &[], kind)
                .unwrap()
        };
        fb("confirm");
        fb("dismiss");
        fb("dismiss");
        let retired = |db: &Db| -> String {
            db.with_conn(|conn| {
                Ok(conn.query_row(
                    "SELECT retired FROM language_patterns WHERE scope = ?",
                    params![rc],
                    |r| r.get::<_, String>(0),
                )?)
            })
            .unwrap()
        };
        assert_eq!(retired(&db), "");
        fb("dismiss");
        assert_ne!(retired(&db), "");
        for _ in 0..4 {
            fb("confirm");
        }
        assert_ne!(retired(&db), "");
        fb("confirm");
        assert_eq!(retired(&db), "");
        // Global promotion: same phrasing confirmed in 2 conversations.
        let g1 = nid("convG1");
        let g2 = nid("convG2b");
        mk_conv(&db, &g1, "", 0);
        mk_conv(&db, &g2, "", 0);
        for _ in 0..3 {
            record_feedback(&db, "on it, boss", "commitment", &g1, &[], "confirm")
                .unwrap();
            record_feedback(&db, "on it, boss", "commitment", &g2, &[], "confirm")
                .unwrap();
        }
        assert_eq!(
            query_i64(
                &db,
                "SELECT confirms FROM language_patterns WHERE scope = ''",
                &[]
            ),
            6
        );
        let sig2 = teach_from_manual(&db, "I'll handle the invitations", "commitment", &g1)
            .unwrap();
        assert!(!sig2.is_empty());
    }

    #[test]
    fn suggestion_lifecycle() {
        let db = fresh();
        let conv = nid("convH");
        mk_conv(&db, &conv, "", 0);
        mk_contact(&db, "c-shy", "Shy");
        mk_member(&db, &conv, "c-shy");
        let msg = mk_msg(&db, &conv, "I'll send the contract tomorrow", "out");
        let s1 = track_message(&db, &msg).unwrap().unwrap();
        assert_eq!(s1.class_, "commitment");
        assert_eq!(s1.due_date, local_day(1));
        assert!(track_message(&db, &msg).unwrap().is_none());
        assert_eq!(list_suggestions(&db, &conv).unwrap().len(), 1);
        let before = query_i64(&db, "SELECT COUNT(*) FROM commitments", &[]);
        let rec = match confirm_suggestion(&db, &s1.id, &ConfirmOpts::default()).unwrap()
        {
            Confirmed::Commitment(c) => c,
            Confirmed::Decision(_) => panic!("expected commitment"),
        };
        assert_eq!(rec.text, "I'll send the contract tomorrow");
        assert_eq!(rec.source, "suggested");
        assert_eq!(rec.due_date, local_day(1));
        assert!(get_suggestion(&db, &s1.id).unwrap().is_none());
        assert_eq!(query_i64(&db, "SELECT COUNT(*) FROM commitments", &[]), before + 1);
        assert!(
            query_i64(
                &db,
                "SELECT confirms FROM language_patterns WHERE scope = ?",
                &[&conv]
            ) >= 1
        );
        // Decision confirm.
        let grp = nid("convH2");
        mk_conv(&db, &grp, "Team", 1);
        mk_member(&db, &grp, "c-shy");
        mk_contact(&db, "c-abby", "Abby");
        mk_member(&db, &grp, "c-abby");
        let msg2 = mk_msg(&db, &grp, "It's decided, we're going with the oak finish", "out");
        let s2 = track_message(&db, &msg2).unwrap().unwrap();
        assert_eq!(s2.class_, "decision");
        let drec = match confirm_suggestion(&db, &s2.id, &ConfirmOpts::default()).unwrap()
        {
            Confirmed::Decision(d) => d,
            Confirmed::Commitment(_) => panic!("expected decision"),
        };
        assert!(drec.text.contains("oak finish"));
        assert!(drec.participants.contains("c-shy"));
        // Dismiss.
        let msg3 = mk_msg(&db, &conv, "I'll call you back soon", "out");
        let s3 = track_message(&db, &msg3).unwrap().unwrap();
        dismiss_suggestion(&db, &s3.id).unwrap();
        assert!(get_suggestion(&db, &s3.id).unwrap().is_none());
        assert_eq!(query_i64(&db, "SELECT COUNT(*) FROM commitments", &[]), before + 1);
        let sig = derive_signature("I'll call you back soon", &["Shy".to_string()]);
        assert_eq!(
            query_i64(
                &db,
                "SELECT dismissals FROM language_patterns WHERE scope = ? AND pattern = ?",
                &[&conv, &sig]
            ),
            1
        );
        assert!(confirm_suggestion(&db, "missing", &ConfirmOpts::default()).is_err());
        assert!(dismiss_suggestion(&db, "missing").is_err());
        // Nothing auto-created.
        let msg4 = mk_msg(&db, &conv, "I'll book the flights tonight", "out");
        let c_before = query_i64(&db, "SELECT COUNT(*) FROM commitments", &[]);
        let d_before = query_i64(&db, "SELECT COUNT(*) FROM decisions", &[]);
        track_message(&db, &msg4).unwrap();
        assert_eq!(query_i64(&db, "SELECT COUNT(*) FROM commitments", &[]), c_before);
        assert_eq!(query_i64(&db, "SELECT COUNT(*) FROM decisions", &[]), d_before);
        // 7-day expiry.
        let old = create_suggestion(
            &db,
            &NewSuggestion {
                conversation_id: conv.clone(),
                message_id: nid("oldmsg"),
                class_: "commitment".into(),
                reason: "old".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .unwrap();
        let old_iso = crate::db::iso_from_millis(now_millis() - 8 * DAY_MS);
        exec(
            &db,
            "UPDATE suggestions SET created_at = ? WHERE id = ?",
            &[&old_iso, &old.id],
        );
        assert_eq!(sweep_expired_suggestions(&db).unwrap(), 1);
        assert!(get_suggestion(&db, &old.id).unwrap().is_none());
        assert!(!list_suggestions(&db, &conv).unwrap().is_empty());
        // Per-message dedupe across classes.
        let dup = create_suggestion(
            &db,
            &NewSuggestion {
                conversation_id: conv.clone(),
                message_id: msg4.id.clone(),
                class_: "commitment".into(),
                reason: "x".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(dup.is_none());
        // Failed outgoing messages never produce suggestions.
        let fm = db
            .insert_message(NewMessage {
                conversation_id: conv.clone(),
                channel: "sms".into(),
                direction: "out".into(),
                body: "I'll send the contract tomorrow morning".into(),
                status: "failed".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(track_message(&db, &fm).unwrap().is_none());
    }

    #[test]
    fn global_views_and_cascade() {
        let db = fresh();
        let conv = nid("convI");
        mk_conv(&db, &conv, "Weekend", 1);
        mk_contact(&db, "c-d", "Danyetta");
        mk_member(&db, &conv, "c-d");
        create_commitment(
            &db,
            &NewCommitment {
                due_date: Some(local_day(0)),
                ..nc(&conv, "Global view item")
            },
        )
        .unwrap();
        create_decision(
            &db,
            &NewDecision {
                conversation_id: conv.clone(),
                text: "Global decision".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let all = list_all_commitments(&db, "", false).unwrap();
        let hit = all
            .iter()
            .find(|c| c.commitment.text == "Global view item")
            .unwrap();
        assert_eq!(hit.conversation_title, "Weekend");
        assert!(!list_all_commitments(&db, "view item", false)
            .unwrap()
            .is_empty());
        assert!(list_all_decisions(&db, "", false)
            .unwrap()
            .iter()
            .any(|d| d.decision.text == "Global decision"));
        exec(
            &db,
            "UPDATE conversations SET archived = 1 WHERE id = ?",
            &[&conv],
        );
        assert!(!list_all_commitments(&db, "", false)
            .unwrap()
            .iter()
            .any(|c| c.commitment.text == "Global view item"));
        assert!(list_all_commitments(&db, "", true)
            .unwrap()
            .iter()
            .any(|c| c.commitment.text == "Global view item"));
        let sig = teach_from_manual(&db, "I'll water the plants", "commitment", &conv)
            .unwrap();
        assert!(!sig.is_empty());
        // A global pattern that must survive the cascade.
        let other = nid("convJ");
        mk_conv(&db, &other, "", 0);
        for _ in 0..3 {
            record_feedback(&db, "on it, boss", "commitment", &conv, &[], "confirm")
                .unwrap();
            record_feedback(&db, "on it, boss", "commitment", &other, &[], "confirm")
                .unwrap();
        }
        let counts = |db: &Db| {
            (
                query_i64(
                    db,
                    "SELECT COUNT(*) FROM commitments WHERE conversation_id = ?",
                    &[&conv],
                ),
                query_i64(
                    db,
                    "SELECT COUNT(*) FROM decisions WHERE conversation_id = ?",
                    &[&conv],
                ),
                query_i64(
                    db,
                    "SELECT COUNT(*) FROM suggestions WHERE conversation_id = ?",
                    &[&conv],
                ),
                query_i64(
                    db,
                    "SELECT COUNT(*) FROM language_patterns WHERE scope = ?",
                    &[&conv],
                ),
            )
        };
        let (c, d, _, p) = counts(&db);
        assert!(c > 0 && d > 0 && p > 0);
        db.delete_conversation_data(&conv).unwrap();
        assert_eq!(counts(&db), (0, 0, 0, 0));
        assert!(
            query_i64(
                &db,
                "SELECT COUNT(*) FROM language_patterns WHERE scope = ''",
                &[]
            ) > 0
        );
    }

    #[test]
    fn regex_engine_spot_checks() {
        // Separator lines, incl. the \s*$ crossing into following blank lines.
        assert_eq!(strip_quotes("hello\n-- \nSignature"), "hello\n\nSignature");
        assert_eq!(strip_quotes("hello\n___\n\nworld"), "hello\n\nworld");
        assert_eq!(strip_quotes("-- x \n\n y"), "y");
        // Contraction expansion order.
        assert_eq!(expand_contractions("we're"), " we are ");
        // \bn't\b never fires inside "don't" (no boundary before the n) —
        // verbatim JS behavior, confirmed against the original.
        assert_eq!(expand_contractions("don't"), "don't");
        assert_eq!(expand_contractions("i'll"), " i will ");
        // Date/time tokens.
        assert!(rx(DATE_TOKEN).is_match("by friday"));
        assert!(rx(DATE_TOKEN).is_match("in 3 days"));
        assert!(rx(DATE_TOKEN).is_match("by 5pm"));
        assert!(!rx(DATE_TOKEN).is_match("by 123"));
        assert!(rx(TIME_TOKEN).is_match("at 3:30"));
        assert!(!rx(TIME_TOKEN).is_match("at 3"));
    }
}

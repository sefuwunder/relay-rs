//! Fuzzy natural-language date/time parsing + meeting-request detection:
//! port of `public/dates.js` (re-exported server-side by `src/dates.ts`).
//!
//! The JS original is three master regexes (time+date, date-first,
//! time-only) tried in order, each leftmost-match with ordered
//! alternations. There is no regex crate in the minimal set, so this is a
//! hand-rolled backtracking matcher that enumerates subpattern candidates
//! in exactly the regex preference order (greedy quantifiers longest-first,
//! optionals present-first, alternations in source order) and takes the
//! first composition that matches — the same match the JS engine finds.
//!
//! Everything is computed in the LOCAL timezone (the server's, here);
//! returned ISO strings are UTC. Day arithmetic is fixed-millisecond
//! (`midnight + n * 86400000`) exactly as in JS, DST wobble included.

use crate::db::now_millis;
use crate::tz::{civil_from_days, days_from_civil, iso_from_millis, local_zone, Zone, DAY_MS};
use serde::Serialize;
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ParsedDateTime {
    pub start: String,
    pub end: String,
    #[serde(rename = "matchedText")]
    pub matched_text: String,
    #[serde(rename = "timeExplicit")]
    pub time_explicit: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MeetingRequest {
    pub start: String,
    pub end: String,
    #[serde(rename = "matchedText")]
    pub matched_text: String,
    pub cue: String,
}

// ---------- character classes (JS, no `u` flag) ----------

fn is_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// JS `\s` / `String.prototype.trim` whitespace.
fn is_js_space(c: char) -> bool {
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

struct Text {
    chars: Vec<char>,
    /// Byte offset of each char, plus the end offset.
    bytes: Vec<usize>,
    src: String,
}

impl Text {
    fn new(s: &str) -> Text {
        let mut chars = Vec::new();
        let mut bytes = Vec::new();
        for (b, c) in s.char_indices() {
            bytes.push(b);
            chars.push(c);
        }
        bytes.push(s.len());
        Text { chars, bytes, src: s.to_string() }
    }
    fn len(&self) -> usize {
        self.chars.len()
    }
    fn slice(&self, a: usize, b: usize) -> String {
        self.src[self.bytes[a]..self.bytes[b]].to_string()
    }
    fn word_boundary(&self, pos: usize) -> bool {
        let before = pos > 0 && is_word(self.chars[pos - 1]);
        let after = pos < self.len() && is_word(self.chars[pos]);
        before != after
    }
    /// Case-insensitive (ASCII) literal match at `pos`; returns end pos.
    fn lit(&self, pos: usize, lit: &str) -> Option<usize> {
        let n = lit.chars().count();
        if pos + n > self.len() {
            return None;
        }
        for (i, lc) in lit.chars().enumerate() {
            if !self.chars[pos + i].eq_ignore_ascii_case(&lc) {
                return None;
            }
        }
        Some(pos + n)
    }
    /// Ends for `\s{min,}` at `pos`, greedy longest first.
    fn ws_ends(&self, pos: usize, min: usize) -> Vec<usize> {
        let mut run = 0;
        while pos + run < self.len() && is_js_space(self.chars[pos + run]) {
            run += 1;
        }
        if run < min {
            return Vec::new();
        }
        (min..=run).rev().map(|k| pos + k).collect()
    }
    /// (end, digit-string) for `\d{min,max}` at `pos`, greedy longest first.
    fn digit_ends(&self, pos: usize, min: usize, max: usize) -> Vec<(usize, String)> {
        let mut run = 0;
        while pos + run < self.len() && self.chars[pos + run].is_ascii_digit() {
            run += 1;
        }
        if run < min {
            return Vec::new();
        }
        (min..=run.min(max))
            .rev()
            .map(|k| (pos + k, self.slice(pos, pos + k)))
            .collect()
    }
}

// ---------- capture groups ----------

#[derive(Clone, Default, Debug)]
struct Groups {
    rel: Option<String>,
    thisnext: Option<String>,
    wn: Option<String>,
    wd: Option<String>,
    in_n: Option<String>,
    in_u: Option<String>,
    mon: Option<String>,
    mday: Option<String>,
    mday2: Option<String>,
    mon2: Option<String>,
    iso: Option<String>,
    tod: Option<String>,
    h12: Option<String>,
    m12: Option<String>,
    ap: Option<String>,
    h24: Option<String>,
    m24: Option<String>,
    durn: Option<String>,
    duru: Option<String>,
    durhalf: bool,
    durone: bool,
}

type Cand = (usize, Groups);

/// Weekday variants in regex preference order: `mon(?:day)?|tue(?:s(?:day)?)?|…`
const WEEKDAY_VARIANTS: &[&str] = &[
    "monday", "mon", "tuesday", "tues", "tue", "wednesday", "wed", "thursday", "thur", "thu",
    "friday", "fri", "saturday", "sat", "sunday", "sun",
];
/// Month variants: `jan(?:uary)?|feb(?:ruary)?|…|sep(?:t(?:ember)?)?|…`
const MONTH_VARIANTS: &[&str] = &[
    "january", "jan", "february", "feb", "march", "mar", "april", "apr", "may", "june", "jun",
    "july", "jul", "august", "aug", "september", "sept", "sep", "october", "oct", "november",
    "nov", "december", "dec",
];

fn weekday_cands(t: &Text, pos: usize) -> Vec<(usize, String)> {
    WEEKDAY_VARIANTS
        .iter()
        .filter_map(|v| t.lit(pos, v).map(|e| (e, t.slice(pos, e))))
        .collect()
}

fn month_cands(t: &Text, pos: usize) -> Vec<(usize, String)> {
    MONTH_VARIANTS
        .iter()
        .filter_map(|v| t.lit(pos, v).map(|e| (e, t.slice(pos, e))))
        .collect()
}

/// `(?:st|nd|rd|th)?` — present first, then absent.
fn ordinal_ends(t: &Text, pos: usize) -> Vec<usize> {
    let mut out: Vec<usize> = ["st", "nd", "rd", "th"]
        .iter()
        .filter_map(|v| t.lit(pos, v))
        .collect();
    out.push(pos);
    out
}

/// DATE_SRC alternatives, in source order.
fn date_cands(t: &Text, pos: usize) -> Vec<Cand> {
    let mut out = Vec::new();
    // (?<rel>day\s+after\s+tomorrow|tonight|tomorrow|today)
    if let Some(p) = t.lit(pos, "day") {
        for p in t.ws_ends(p, 1) {
            if let Some(p) = t.lit(p, "after") {
                for p in t.ws_ends(p, 1) {
                    if let Some(e) = t.lit(p, "tomorrow") {
                        let mut g = Groups::default();
                        g.rel = Some(t.slice(pos, e));
                        out.push((e, g));
                    }
                }
            }
        }
    }
    for lit in ["tonight", "tomorrow", "today"] {
        if let Some(e) = t.lit(pos, lit) {
            let mut g = Groups::default();
            g.rel = Some(t.slice(pos, e));
            out.push((e, g));
        }
    }
    // (?<thisnext>this|next)\s+(?<wn>WD)
    for lit in ["this", "next"] {
        if let Some(p) = t.lit(pos, lit) {
            for p in t.ws_ends(p, 1) {
                for (e, wn) in weekday_cands(t, p) {
                    let mut g = Groups::default();
                    g.thisnext = Some(t.slice(pos, pos + lit.len()));
                    g.wn = Some(wn);
                    out.push((e, g));
                }
            }
        }
    }
    // (?<wd>WD)
    for (e, wd) in weekday_cands(t, pos) {
        let mut g = Groups::default();
        g.wd = Some(wd);
        out.push((e, g));
    }
    // in\s+(?<inN>\d+)\s+(?<inU>minute|hour|day|week)s?
    if let Some(p) = t.lit(pos, "in") {
        for p in t.ws_ends(p, 1) {
            for (p, n) in t.digit_ends(p, 1, usize::MAX) {
                for p in t.ws_ends(p, 1) {
                    for unit in ["minute", "hour", "day", "week"] {
                        if let Some(e) = t.lit(p, unit) {
                            // s? — present first.
                            for e in [t.lit(e, "s"), Some(e)].into_iter().flatten() {
                                let mut g = Groups::default();
                                g.in_n = Some(n.clone());
                                g.in_u = Some(t.slice(p, p + unit.len()));
                                out.push((e, g));
                            }
                        }
                    }
                }
            }
        }
    }
    // (?<mon>MON)\s+(?<mday>\d{1,2})(?:st|nd|rd|th)?
    for (p, mon) in month_cands(t, pos) {
        for p in t.ws_ends(p, 1) {
            for (p, mday) in t.digit_ends(p, 1, 2) {
                for e in ordinal_ends(t, p) {
                    let mut g = Groups::default();
                    g.mon = Some(mon.clone());
                    g.mday = Some(mday.clone());
                    out.push((e, g));
                }
            }
        }
    }
    // (?<mday2>\d{1,2})(?:st|nd|rd|th)?\s+(?<mon2>MON)
    for (p, mday2) in t.digit_ends(pos, 1, 2) {
        for p in ordinal_ends(t, p) {
            for p in t.ws_ends(p, 1) {
                for (e, mon2) in month_cands(t, p) {
                    let mut g = Groups::default();
                    g.mday2 = Some(mday2.clone());
                    g.mon2 = Some(mon2);
                    out.push((e, g));
                }
            }
        }
    }
    // (?<iso>\d{4}-\d{1,2}-\d{1,2})
    for (p, _) in t.digit_ends(pos, 4, 4) {
        if t.chars.get(p) == Some(&'-') {
            for (p, _) in t.digit_ends(p + 1, 1, 2) {
                if t.chars.get(p) == Some(&'-') {
                    for (e, _) in t.digit_ends(p + 1, 1, 2) {
                        let mut g = Groups::default();
                        g.iso = Some(t.slice(pos, e));
                        out.push((e, g));
                    }
                }
            }
        }
    }
    out
}

/// TIME_SRC alternatives, in source order.
fn time_cands(t: &Text, pos: usize) -> Vec<Cand> {
    let mut out = Vec::new();
    // (?<tod>noon|midnight|morning|afternoon|evening)
    for lit in ["noon", "midnight", "morning", "afternoon", "evening"] {
        if let Some(e) = t.lit(pos, lit) {
            let mut g = Groups::default();
            g.tod = Some(t.slice(pos, e));
            out.push((e, g));
        }
    }
    // (?<h12>\d{1,2})(?::(?<m12>\d{2}))?\s*(?<ap>am|pm)
    for (p, h12) in t.digit_ends(pos, 1, 2) {
        // Optional :MM present first, then absent.
        let mut mids: Vec<(usize, Option<String>)> = Vec::new();
        if t.chars.get(p) == Some(&':') {
            for (e, m) in t.digit_ends(p + 1, 2, 2) {
                mids.push((e, Some(m)));
            }
        }
        mids.push((p, None));
        for (p, m12) in mids {
            for p in t.ws_ends(p, 0) {
                for ap in ["am", "pm"] {
                    if let Some(e) = t.lit(p, ap) {
                        let mut g = Groups::default();
                        g.h12 = Some(h12.clone());
                        g.m12 = m12.clone();
                        g.ap = Some(t.slice(p, e));
                        out.push((e, g));
                    }
                }
            }
        }
    }
    // (?<h24>\d{1,2}):(?<m24>\d{2})
    for (p, h24) in t.digit_ends(pos, 1, 2) {
        if t.chars.get(p) == Some(&':') {
            for (e, m24) in t.digit_ends(p + 1, 2, 2) {
                let mut g = Groups::default();
                g.h24 = Some(h24.clone());
                g.m24 = Some(m24);
                out.push((e, g));
            }
        }
    }
    out
}

/// DUR_SRC alternatives, in source order.
fn dur_cands(t: &Text, pos: usize) -> Vec<Cand> {
    let mut out = Vec::new();
    // for\s+(?<durn>\d+)\s*(?<duru>min(?:ute)?s?|hours?)
    if let Some(p) = t.lit(pos, "for") {
        for p in t.ws_ends(p, 1) {
            for (p, n) in t.digit_ends(p, 1, usize::MAX) {
                for p in t.ws_ends(p, 0) {
                    for unit in ["minutes", "minute", "mins", "min", "hours", "hour"] {
                        if let Some(e) = t.lit(p, unit) {
                            let mut g = Groups::default();
                            g.durn = Some(n.clone());
                            g.duru = Some(t.slice(p, e));
                            out.push((e, g));
                        }
                    }
                }
            }
        }
    }
    // (?:for\s+)?(?<durhalf>half)\s+an?\s+hour
    // (?:for\s+)?an?\s+(?<durone>hour)
    let mut starts = Vec::new();
    if let Some(p) = t.lit(pos, "for") {
        starts.extend(t.ws_ends(p, 1));
    }
    starts.push(pos);
    for p in &starts {
        if let Some(p) = t.lit(*p, "half") {
            for p in t.ws_ends(p, 1) {
                for a in ["an", "a"] {
                    if let Some(p) = t.lit(p, a) {
                        for p in t.ws_ends(p, 1) {
                            if let Some(e) = t.lit(p, "hour") {
                                let mut g = Groups::default();
                                g.durhalf = true;
                                out.push((e, g));
                            }
                        }
                    }
                }
            }
        }
    }
    for p in &starts {
        for a in ["an", "a"] {
            if let Some(p) = t.lit(*p, a) {
                for p in t.ws_ends(p, 1) {
                    if let Some(e) = t.lit(p, "hour") {
                        let mut g = Groups::default();
                        g.durone = true;
                        out.push((e, g));
                    }
                }
            }
        }
    }
    out
}

fn merge_into(base: &Groups, patch: &Groups) -> Groups {
    let mut g = base.clone();
    if patch.rel.is_some() { g.rel = patch.rel.clone(); }
    if patch.thisnext.is_some() { g.thisnext = patch.thisnext.clone(); }
    if patch.wn.is_some() { g.wn = patch.wn.clone(); }
    if patch.wd.is_some() { g.wd = patch.wd.clone(); }
    if patch.in_n.is_some() { g.in_n = patch.in_n.clone(); }
    if patch.in_u.is_some() { g.in_u = patch.in_u.clone(); }
    if patch.mon.is_some() { g.mon = patch.mon.clone(); }
    if patch.mday.is_some() { g.mday = patch.mday.clone(); }
    if patch.mday2.is_some() { g.mday2 = patch.mday2.clone(); }
    if patch.mon2.is_some() { g.mon2 = patch.mon2.clone(); }
    if patch.iso.is_some() { g.iso = patch.iso.clone(); }
    if patch.tod.is_some() { g.tod = patch.tod.clone(); }
    if patch.h12.is_some() { g.h12 = patch.h12.clone(); }
    if patch.m12.is_some() { g.m12 = patch.m12.clone(); }
    if patch.ap.is_some() { g.ap = patch.ap.clone(); }
    if patch.h24.is_some() { g.h24 = patch.h24.clone(); }
    if patch.m24.is_some() { g.m24 = patch.m24.clone(); }
    if patch.durn.is_some() { g.durn = patch.durn.clone(); }
    if patch.duru.is_some() { g.duru = patch.duru.clone(); }
    if patch.durhalf { g.durhalf = true; }
    if patch.durone { g.durone = true; }
    g
}

/// `(?:\s*,?\s*(?:DUR))?` after a match ending at `pos` with groups `g`:
/// the duration-extended match first (regex preference), else unchanged.
fn finish_with_dur(t: &Text, pos: usize, g: &Groups) -> (usize, Groups) {
    for a in t.ws_ends(pos, 0) {
        let comma_opts: Vec<usize> = if t.chars.get(a) == Some(&',') {
            vec![a + 1, a]
        } else {
            vec![a]
        };
        for c in comma_opts {
            for b in t.ws_ends(c, 0) {
                for (e, dg) in dur_cands(t, b) {
                    return (e, merge_into(g, &dg));
                }
            }
        }
    }
    (pos, g.clone())
}

/// `(?:at\s+)?` starting positions, present first then absent.
fn at_starts(t: &Text, pos: usize) -> Vec<usize> {
    let mut out = Vec::new();
    if let Some(p) = t.lit(pos, "at") {
        out.extend(t.ws_ends(p, 1));
    }
    out.push(pos);
    out
}

/// RE_TIME_DATE at match start `pos` (caller checked `\b`).
fn match_time_date(t: &Text, pos: usize) -> Option<(usize, Groups)> {
    for p in at_starts(t, pos) {
        for (p, tg) in time_cands(t, p) {
            for p in t.ws_ends(p, 1) {
                // (?:on\s+)? then \b DATE \b
                let mut starts = Vec::new();
                if let Some(q) = t.lit(p, "on") {
                    starts.extend(t.ws_ends(q, 1));
                }
                starts.push(p);
                for q in starts {
                    if !t.word_boundary(q) {
                        continue;
                    }
                    for (e, dg) in date_cands(t, q) {
                        if t.word_boundary(e) {
                            let g = merge_into(&tg, &dg);
                            return Some(finish_with_dur(t, e, &g));
                        }
                    }
                }
            }
        }
    }
    None
}

/// RE_DATE_FIRST at match start `pos`: optional `\b(on|by)\s+` prefix first,
/// then the bare `\b DATE` at `pos`.
fn match_date_first(t: &Text, pos: usize) -> Option<(usize, Groups)> {
    let mut starts: Vec<usize> = Vec::new();
    if t.word_boundary(pos) {
        for lit in ["on", "by"] {
            if let Some(p) = t.lit(pos, lit) {
                starts.extend(t.ws_ends(p, 1));
            }
        }
    }
    starts.push(pos);
    for q in starts {
        if !t.word_boundary(q) {
            continue;
        }
        for (e, dg) in date_cands(t, q) {
            if !t.word_boundary(e) {
                continue;
            }
            // (?:\s+(?:at\s+)?TIME)? present first…
            for p in t.ws_ends(e, 1) {
                for p in at_starts(t, p) {
                    for (te, tg) in time_cands(t, p) {
                        let g = merge_into(&dg, &tg);
                        return Some(finish_with_dur(t, te, &g));
                    }
                }
            }
            // …then absent.
            return Some(finish_with_dur(t, e, &dg));
        }
    }
    None
}

/// RE_TIME_ONLY at match start `pos` (caller checked `\b`).
fn match_time_only(t: &Text, pos: usize) -> Option<(usize, Groups)> {
    for p in at_starts(t, pos) {
        for (e, tg) in time_cands(t, p) {
            return Some(finish_with_dur(t, e, &tg));
        }
    }
    None
}

/// Leftmost match of one master pattern: (start, end, groups).
fn search(
    t: &Text,
    m: fn(&Text, usize) -> Option<(usize, Groups)>,
) -> Option<(usize, usize, Groups)> {
    for pos in 0..=t.len() {
        if !t.word_boundary(pos) {
            continue;
        }
        if let Some((e, g)) = m(t, pos) {
            return Some((pos, e, g));
        }
    }
    None
}

// ---------- resolution (resolveGroups / timeInfo / durMinutes) ----------

fn parse_digits(s: &str) -> i64 {
    // JS parseInt on a digit run; saturate instead of going float.
    s.parse::<i64>().unwrap_or(i64::MAX / 4)
}

enum TimeInfo {
    None,
    Invalid,
    Minutes { min: i64, bare: bool },
}

fn time_info(g: &Groups) -> TimeInfo {
    if let Some(tod) = &g.tod {
        let min = match tod.to_ascii_lowercase().as_str() {
            "noon" => 720,
            "midnight" => 0,
            "morning" => 540,
            "afternoon" => 840,
            _ => 1080, // evening
        };
        return TimeInfo::Minutes { min, bare: false };
    }
    if let Some(h12) = &g.h12 {
        let mut h = parse_digits(h12);
        let mi = g.m12.as_deref().map(parse_digits).unwrap_or(0);
        let ap = g.ap.as_deref().unwrap_or("").to_ascii_lowercase();
        if !(1..=12).contains(&h) || mi > 59 {
            return TimeInfo::Invalid;
        }
        if ap == "pm" && h < 12 {
            h += 12;
        }
        if ap == "am" && h == 12 {
            h = 0;
        }
        return TimeInfo::Minutes { min: h * 60 + mi, bare: false };
    }
    if let Some(h24) = &g.h24 {
        let h = parse_digits(h24);
        let mi = g.m24.as_deref().map(parse_digits).unwrap_or(0);
        if h > 23 || mi > 59 {
            return TimeInfo::Invalid;
        }
        // "1:30" (h <= 12) → nearer of 1:30am / 1:30pm.
        return TimeInfo::Minutes { min: h * 60 + mi, bare: h <= 12 };
    }
    TimeInfo::None
}

fn dur_minutes(g: &Groups) -> i64 {
    if let Some(n) = &g.durn {
        let n = parse_digits(n);
        let unit = g.duru.as_deref().unwrap_or("");
        return if unit.to_ascii_lowercase().starts_with('m') {
            n
        } else {
            n.saturating_mul(60)
        };
    }
    if g.durhalf {
        return 30;
    }
    if g.durone {
        return 60;
    }
    0
}

fn wd_index(name: &str) -> i64 {
    match name[..3].to_ascii_lowercase().as_str() {
        "sun" => 0,
        "mon" => 1,
        "tue" => 2,
        "wed" => 3,
        "thu" => 4,
        "fri" => 5,
        "sat" => 6,
        _ => 0,
    }
}

fn mon_index(name: &str) -> i64 {
    match name[..3].to_ascii_lowercase().as_str() {
        "jan" => 0,
        "feb" => 1,
        "mar" => 2,
        "apr" => 3,
        "may" => 4,
        "jun" => 5,
        "jul" => 6,
        "aug" => 7,
        "sep" => 8,
        "oct" => 9,
        "nov" => 10,
        _ => 11, // dec
    }
}

/// resolveGroups: (start_ms, end_ms) or None.
fn resolve_groups(g: &Groups, now: i64, zone: &Zone) -> Option<(i64, i64)> {
    let (ref_y, ref_mo, ref_d, ..) = zone.local_parts(now);
    let midnight = zone.wall_to_utc_ms(ref_y, ref_mo, ref_d, 0, 0, 0);
    let mut day_ms = midnight;
    let mut tod_min: i64 = 9 * 60;
    let mut relative_start: i64 = 0;

    if let Some(rel) = &g.rel {
        let r: String = rel
            .to_ascii_lowercase()
            .split(|c| is_js_space(c))
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        match r.as_str() {
            "tomorrow" => day_ms = midnight + DAY_MS,
            "day after tomorrow" => day_ms = midnight + 2 * DAY_MS,
            "tonight" => tod_min = 20 * 60,
            _ => {} // today
        }
    } else if g.wn.is_some() || g.wd.is_some() {
        let idx = wd_index(g.wn.as_deref().or(g.wd.as_deref()).unwrap());
        let mut delta = (idx - zone.local_weekday(midnight) + 7) % 7;
        if g.thisnext
            .as_deref()
            .map(|s| s.eq_ignore_ascii_case("next"))
            .unwrap_or(false)
            && delta < 7
        {
            delta += 7;
        }
        day_ms = midnight + delta * DAY_MS;
    } else if let Some(in_n) = &g.in_n {
        let n = parse_digits(in_n);
        let u = g
            .in_u
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .chars()
            .next()
            .unwrap_or(' ');
        let add = match u {
            'm' => n.saturating_mul(60_000),
            'h' => n.saturating_mul(3_600_000),
            'd' => n.saturating_mul(DAY_MS),
            _ => n.saturating_mul(7 * DAY_MS),
        };
        relative_start = now.saturating_add(add);
    } else if g.mon.is_some() || g.mon2.is_some() {
        let mi = mon_index(g.mon.as_deref().or(g.mon2.as_deref()).unwrap());
        let dy = parse_digits(g.mday.as_deref().or(g.mday2.as_deref()).unwrap());
        let mut cand = zone.wall_to_utc_ms(ref_y, mi + 1, dy, 0, 0, 0);
        if cand + tod_min * 60_000 <= now {
            cand = zone.wall_to_utc_ms(ref_y + 1, mi + 1, dy, 0, 0, 0);
        }
        day_ms = cand;
    } else if let Some(iso) = &g.iso {
        let p: Vec<i64> = iso.split('-').map(parse_digits).collect();
        // JS: new Date(+p[0], +p[1]-1, +p[2]) — local midnight, with
        // month/day overflow normalized by the Date constructor.
        let y = p[0] + (p[1] - 1).div_euclid(12);
        let mo = (p[1] - 1).rem_euclid(12) + 1;
        let (ny, nmo, nd) = civil_from_days(days_from_civil(y, mo, p[2]));
        day_ms = zone.wall_to_utc_ms(ny, nmo, nd, 0, 0, 0);
    } else if g.tod.is_none() && g.h12.is_none() && g.h24.is_none() {
        return None;
    }

    let ti = time_info(g);
    if matches!(ti, TimeInfo::Invalid) {
        return None;
    }
    let is_weekday = g.wn.is_some() || g.wd.is_some();
    let start = if relative_start != 0 {
        relative_start
    } else if let TimeInfo::Minutes { min, bare: true } = ti {
        let c1 = day_ms + min * 60_000;
        let c2 = day_ms + (min + 720) * 60_000;
        let fut: Vec<i64> = [c1, c2].into_iter().filter(|t| *t > now).collect();
        if fut.is_empty() {
            c1 + DAY_MS
        } else {
            *fut.iter().min().unwrap()
        }
    } else {
        let min = match ti {
            TimeInfo::Minutes { min, .. } => min,
            _ => tod_min,
        };
        let mut start = day_ms + min * 60_000;
        if is_weekday {
            if start <= now {
                start += 7 * DAY_MS;
            }
        } else {
            let mut guard = 0;
            while start <= now && guard < 8 {
                guard += 1;
                start += DAY_MS;
            }
        }
        start
    };
    let dur = {
        let d = dur_minutes(g);
        if d == 0 {
            60
        } else {
            d
        }
    };
    Some((start, start.saturating_add(dur.saturating_mul(60_000))))
}

/// parseDateTime(text, nowMs) in an explicit zone (tests / callers that
/// already resolved the local zone).
pub fn parse_date_time_in(text: &str, now_ms: i64, zone: &Zone) -> Option<ParsedDateTime> {
    if text.is_empty() {
        return None;
    }
    let t = Text::new(text);
    let (start, end, g) = search(&t, match_time_date)
        .or_else(|| search(&t, match_date_first))
        .or_else(|| search(&t, match_time_only))?;
    let (start_ms, end_ms) = resolve_groups(&g, now_ms, zone)?;
    Some(ParsedDateTime {
        start: iso_from_millis(start_ms)?,
        end: iso_from_millis(end_ms)?,
        matched_text: t
            .slice(start, end)
            .trim_matches(is_js_space)
            .to_string(),
        time_explicit: g.tod.is_some() || g.h12.is_some() || g.h24.is_some(),
    })
}

/// parseDateTime(text, nowMs?) — local zone, `nowMs` defaults to now.
pub fn parse_date_time(text: &str, now_ms: Option<i64>) -> Option<ParsedDateTime> {
    let zone: Arc<Zone> = local_zone();
    parse_date_time_in(text, now_ms.unwrap_or_else(now_millis), &zone)
}

// ---------- meeting-request cues (CUE_RE) ----------

/// Candidate ends for one cue alternative at `pos`, preference order.
fn cue_cands(t: &Text, pos: usize) -> Vec<usize> {
    let mut out = Vec::new();
    // meet(?:ing)?s? | call(?:s|ed|ing)? | talk… | chat(?:s|ting)? | sync…
    for (base, suffixes) in [
        ("meet", &["ings", "ing", "s", ""][..]),
        ("call", &["s", "ed", "ing", ""][..]),
        ("talk", &["s", "ed", "ing", ""][..]),
        ("chat", &["s", "ting", ""][..]),
        ("sync", &["s", "ed", "ing", ""][..]),
    ] {
        if let Some(p) = t.lit(pos, base) {
            for suf in suffixes {
                if suf.is_empty() {
                    out.push(p);
                } else if let Some(e) = t.lit(p, suf) {
                    out.push(e);
                }
            }
        }
    }
    for lit in [
        "zoom", "coffee", "lunch", "dinner", "breakfast", "drinks", "appointment", "demo",
        "huddle", "session",
    ] {
        if let Some(e) = t.lit(pos, lit) {
            out.push(e);
        }
    }
    // catch[\s-]?up | stand[\s-]?up
    for base in ["catch", "stand"] {
        if let Some(p) = t.lit(pos, base) {
            let mut starts = Vec::new();
            if p < t.len() && (is_js_space(t.chars[p]) || t.chars[p] == '-') {
                starts.push(p + 1);
            }
            starts.push(p);
            for p in starts {
                if let Some(e) = t.lit(p, "up") {
                    out.push(e);
                }
            }
        }
    }
    // hang\s*out
    if let Some(p) = t.lit(pos, "hang") {
        for p in t.ws_ends(p, 0) {
            if let Some(e) = t.lit(p, "out") {
                out.push(e);
            }
        }
    }
    // get\s+together | how\s+about | are\s+you\s+free
    for words in [
        &["get", "together"][..],
        &["how", "about"][..],
        &["are", "you", "free"][..],
    ] {
        let mut ps = vec![pos];
        for (i, w) in words.iter().enumerate() {
            let mut next = Vec::new();
            for p in ps {
                let starts = if i == 0 { vec![p] } else { t.ws_ends(p, 1) };
                for p in starts {
                    if let Some(e) = t.lit(p, w) {
                        next.push(e);
                    }
                }
            }
            ps = next;
        }
        out.extend(ps);
    }
    // free\s+(?:at|on|this|next|in|today|tomorrow|tonight)
    if let Some(p) = t.lit(pos, "free") {
        for p in t.ws_ends(p, 1) {
            for lit in ["at", "on", "this", "next", "in", "today", "tomorrow", "tonight"] {
                if let Some(e) = t.lit(p, lit) {
                    out.push(e);
                }
            }
        }
    }
    // does\s+[\w\s,'-]{1,40}?\s+work\s+for\s+you  (lazy middle)
    if let Some(p) = t.lit(pos, "does") {
        for p in t.ws_ends(p, 1) {
            for k in 1..=40usize {
                if p + k > t.len() {
                    break;
                }
                let c = t.chars[p + k - 1];
                if !(is_word(c) || is_js_space(c) || c == ',' || c == '\'' || c == '-') {
                    break;
                }
                for q in t.ws_ends(p + k, 1) {
                    if let Some(q) = t.lit(q, "work") {
                        for q in t.ws_ends(q, 1) {
                            if let Some(q) = t.lit(q, "for") {
                                for q in t.ws_ends(q, 1) {
                                    if let Some(e) = t.lit(q, "you") {
                                        out.push(e);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // quick\s+(?:chat|call|sync)
    if let Some(p) = t.lit(pos, "quick") {
        for p in t.ws_ends(p, 1) {
            for lit in ["chat", "call", "sync"] {
                if let Some(e) = t.lit(p, lit) {
                    out.push(e);
                }
            }
        }
    }
    out
}

/// The cue alternatives must be tried in CUE_RE source order, not grouped
/// by helper: re-sort candidates by the alternative that produced them is
/// overkill — JS picks the first alternative that matches AND satisfies
/// the trailing `\b`. Our candidate list is grouped differently, so the
/// search below tries every candidate at a start position and takes the
/// first (in list order) with a word boundary after it. The only order
/// sensitivity is which end position wins when several alternatives match
/// at the same start (e.g. "quick chat" vs "chat" can't share a start;
/// "meetings" vs "meeting" is handled inside one alternative). "free at"
/// vs a bare alternative starting with "free" — there is none. So list
/// order cannot change the matched span here.
fn find_cue(t: &Text) -> Option<(usize, usize)> {
    for pos in 0..t.len() {
        if !t.word_boundary(pos) {
            continue;
        }
        for e in cue_cands(t, pos) {
            if t.word_boundary(e) {
                return Some((pos, e));
            }
        }
    }
    None
}

pub fn detect_meeting_request_in(
    text: &str,
    now_ms: i64,
    zone: &Zone,
) -> Option<MeetingRequest> {
    if text.is_empty() {
        return None;
    }
    let t = Text::new(text);
    let (cs, ce) = find_cue(&t)?;
    let dt = parse_date_time_in(text, now_ms, zone)?;
    Some(MeetingRequest {
        start: dt.start,
        end: dt.end,
        matched_text: dt.matched_text,
        cue: t
            .slice(cs, ce)
            .trim_matches(is_js_space)
            .to_lowercase(),
    })
}

/// detectMeetingRequest(text, nowMs?) — local zone.
pub fn detect_meeting_request(text: &str, now_ms: Option<i64>) -> Option<MeetingRequest> {
    let zone: Arc<Zone> = local_zone();
    detect_meeting_request_in(text, now_ms.unwrap_or_else(now_millis), &zone)
}

// ---------- agreement affirmations ----------

const AFFIRM_PHRASES: &[&str] = &[
    "sounds good",
    "works for me",
    "that works",
    "see you then",
    "looking forward to it",
    "perfect",
    "confirmed",
    "deal",
];
const AFFIRM_WORDS: &[&str] = &[
    "yes", "yeah", "yep", "yup", "ya", "sure", "ok", "okay", "great", "awesome",
];

fn decode_entities(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let ent_len = after
            .bytes()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == b'#')
            .count();
        if ent_len > 0 && after.as_bytes().get(ent_len) == Some(&b';') {
            let ent = &after[..ent_len];
            let decoded = match ent {
                "amp" => Some("&"),
                "lt" => Some("<"),
                "gt" => Some(">"),
                "nbsp" => Some(" "),
                "quot" => Some("\""),
                "#39" | "apos" => Some("'"),
                _ => None,
            };
            if let Some(d) = decoded {
                out.push_str(d);
                rest = &after[ent_len + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The HTML-to-text pass of firstUtterance: block tags become newlines,
/// the rest are stripped to a space, entities decoded.
fn html_to_text(t: &str) -> String {
    // /<[a-zA-Z][^>]*>/ test
    let looks_html = {
        let b = t.as_bytes();
        (0..b.len().saturating_sub(1)).any(|i| {
            b[i] == b'<' && b[i + 1].is_ascii_alphabetic() && t[i..].contains('>')
        })
    };
    if !looks_html {
        return t.to_string();
    }
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '<' {
            if let Some(gt) = (i..chars.len()).find(|&j| chars[j] == '>') {
                let inner: String = chars[i + 1..gt].iter().collect();
                let lower = inner.to_ascii_lowercase();
                let block_open = ["br", "p", "div", "li", "tr", "h1", "h2", "h3", "h4", "h5", "h6"]
                    .iter()
                    .any(|tag| {
                        lower == *tag
                            || (lower.starts_with(tag)
                                && !lower[tag.len()..]
                                    .chars()
                                    .next()
                                    .map(|c| c.is_ascii_alphanumeric())
                                    .unwrap_or(false))
                    });
                let block_close = [
                    "/p", "/div", "/li", "/tr", "/h1", "/h2", "/h3", "/h4", "/h5", "/h6",
                    "/blockquote",
                ]
                .iter()
                .any(|tag| {
                    if *tag == "/blockquote" {
                        lower == *tag || lower.starts_with("/blockquote")
                    } else {
                        lower == *tag
                    }
                });
                if block_open || block_close {
                    out.push('\n');
                } else {
                    out.push(' ');
                }
                i = gt + 1;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    decode_entities(&out)
}

/// firstUtterance: the sender's own lines, minus quotes/attribution/signatures.
fn first_utterance(text: &str) -> Vec<String> {
    let t = html_to_text(text);
    let mut out = Vec::new();
    for raw in t.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if matches!(line, "--" | "-- " | "__" | "~~") {
            break;
        }
        if line.starts_with(['>', '|', '»']) {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        // /^on .+wrote:?\s*$/i (line is trimmed, so no trailing \s*)
        let wrote = lower.strip_suffix(':').unwrap_or(&lower);
        if wrote.starts_with("on ") && wrote.ends_with("wrote") && wrote.len() >= 9 {
            continue;
        }
        // /^.*\bwrote:\s*$/ — case-sensitive in the original.
        if let Some(head) = line.strip_suffix("wrote:") {
            if head.is_empty()
                || !head.chars().last().map(is_word).unwrap_or(false)
            {
                continue;
            }
        }
        // /^-+\s*original message\s*-+$/i
        {
            let s = lower.trim_start_matches('-');
            if s.len() < lower.len() {
                let s = s.trim_start();
                if let Some(s) = s.strip_prefix("original message") {
                    let s = s.trim_start();
                    if !s.is_empty() && s.chars().all(|c| c == '-') {
                        continue;
                    }
                }
            }
        }
        // /^sent from (my|an) (iphone|ipad|android)/i
        if ["sent from my iphone", "sent from my ipad", "sent from my android",
            "sent from an iphone", "sent from an ipad", "sent from an android"]
            .iter()
            .any(|p| lower.starts_with(p))
        {
            break;
        }
        out.push(line.to_string());
    }
    out
}

/// AFFIRM_NO_RE: \b(but|however|though|although|unless|can't|cannot|won't|not yet)\b
fn affirm_contradiction(tail: &str) -> bool {
    let t = Text::new(tail);
    for pos in 0..t.len() {
        if !t.word_boundary(pos) {
            continue;
        }
        for lit in [
            "but", "however", "though", "although", "unless", "can't", "cannot", "won't",
            "not yet",
        ] {
            if let Some(e) = t.lit(pos, lit) {
                if t.word_boundary(e) {
                    return true;
                }
            }
        }
    }
    false
}

/// detectAffirmation(text) — the matched affirmation, or None.
pub fn detect_affirmation(text: &str) -> Option<String> {
    let mut lines: Vec<String> = first_utterance(text).into_iter().take(3).collect();
    if lines.is_empty() {
        lines = vec![text.trim().to_string()];
    }
    for line in &lines {
        let t = line
            .to_lowercase()
            .trim_end_matches(['.', '!', '…'])
            .trim()
            .to_string();
        if t.is_empty() || t.encode_utf16().count() > 80 || t.contains('?') {
            continue;
        }
        let mut hit: Option<&str> = None;
        for p in AFFIRM_PHRASES {
            if t == *p
                || (t.starts_with(p)
                    && t[p.len()..]
                        .chars()
                        .next()
                        .map(|c| is_js_space(c) || matches!(c, ',' | ';' | ':'))
                        .unwrap_or(false))
            {
                hit = Some(p);
                break;
            }
        }
        if hit.is_none() {
            for w in AFFIRM_WORDS {
                if t == *w
                    || (t.starts_with(w)
                        && t[w.len()..]
                            .chars()
                            .next()
                            .map(|c| is_js_space(c) || matches!(c, ',' | ';' | ':' | '.' | '!'))
                            .unwrap_or(false))
                {
                    hit = Some(w);
                    break;
                }
            }
        }
        let hit = match hit {
            Some(h) => h,
            None => continue,
        };
        let tail = &t[hit.len()..];
        if tail.encode_utf16().count() > 50 {
            continue;
        }
        if affirm_contradiction(tail) {
            continue;
        }
        return Some(hit.to_string());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tz::load_zone;

    // Fixed now: Sunday 2026-09-20 10:00 in America/New_York (the
    // dates-check.ts fixture, pinned to a named zone so the Rust suite is
    // timezone-independent). Expectations are wall times in that zone.
    fn zone() -> Arc<Zone> {
        load_zone("America/New_York").expect("zoneinfo present in lab")
    }
    fn at(z: &Zone, y: i64, mo: i64, d: i64, h: i64, mi: i64) -> i64 {
        z.wall_to_utc_ms(y, mo, d, h, mi, 0)
    }
    fn now(z: &Zone) -> i64 {
        at(z, 2026, 9, 20, 10, 0)
    }
    fn start_ms(r: &Option<ParsedDateTime>) -> i64 {
        r.as_ref()
            .and_then(|r| crate::tz::parse_iso_millis(&r.start))
            .unwrap_or(i64::MIN)
    }
    fn end_ms(r: &Option<ParsedDateTime>) -> i64 {
        r.as_ref()
            .and_then(|r| crate::tz::parse_iso_millis(&r.end))
            .unwrap_or(i64::MIN)
    }

    #[test]
    fn relative_dates() {
        let z = zone();
        let n = now(&z);
        let r = parse_date_time_in("call tomorrow at 1pm?", n, &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 21, 13, 0));
        assert_eq!(end_ms(&r), at(&z, 2026, 9, 21, 14, 0));
        assert_eq!(r.unwrap().matched_text, "tomorrow at 1pm");
        let r = parse_date_time_in("meet today at 4pm", n, &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 20, 16, 0));
        let r = parse_date_time_in("sync day after tomorrow for 30 min", n, &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 22, 9, 0));
        assert_eq!(end_ms(&r), at(&z, 2026, 9, 22, 9, 30));
        let r = parse_date_time_in("meet tonight", n, &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 20, 20, 0));
        let r = parse_date_time_in("meet tomorrow at 12pm for an hour", n, &z);
        assert_eq!(end_ms(&r), at(&z, 2026, 9, 21, 13, 0));
        let r = parse_date_time_in("meet tomorrow for half an hour", n, &z);
        assert_eq!(end_ms(&r), at(&z, 2026, 9, 21, 9, 30));
    }

    #[test]
    fn weekday_nearest_future_rule() {
        let z = zone();
        let n = now(&z);
        let cases = [
            ("lunch friday morning", at(&z, 2026, 9, 25, 9, 0)),
            ("talk this friday at 2pm", at(&z, 2026, 9, 25, 14, 0)),
            ("meet next tuesday 3pm", at(&z, 2026, 9, 29, 15, 0)),
            ("call next monday", at(&z, 2026, 9, 28, 9, 0)),
            ("call this monday", at(&z, 2026, 9, 21, 9, 0)),
            ("call sunday at 3pm", at(&z, 2026, 9, 20, 15, 0)),
            ("call sunday at 8am", at(&z, 2026, 9, 27, 8, 0)),
            ("coffee tue", at(&z, 2026, 9, 22, 9, 0)),
            ("meet on friday at 2pm", at(&z, 2026, 9, 25, 14, 0)),
            ("1pm tomorrow", at(&z, 2026, 9, 21, 13, 0)),
            ("at noon on friday", at(&z, 2026, 9, 25, 12, 0)),
        ];
        for (text, want) in cases {
            let r = parse_date_time_in(text, n, &z);
            assert_eq!(start_ms(&r), want, "{text}");
        }
    }

    #[test]
    fn times_and_bare_hour() {
        let z = zone();
        let n = now(&z);
        let cases = [
            ("zoom at 13:00", at(&z, 2026, 9, 20, 13, 0)),
            ("zoom at 8am", at(&z, 2026, 9, 21, 8, 0)),
            ("call at noon", at(&z, 2026, 9, 20, 12, 0)),
            ("meet at midnight", at(&z, 2026, 9, 21, 0, 0)),
            ("talk friday afternoon", at(&z, 2026, 9, 25, 14, 0)),
            ("dinner sep 25 at 7pm?", at(&z, 2026, 9, 25, 19, 0)),
            ("dinner 25 september at 7pm", at(&z, 2026, 9, 25, 19, 0)),
            ("meet 2026-09-25 at 7pm", at(&z, 2026, 9, 25, 19, 0)),
            // Bare 1:30 at 10:00 → nearer future is 13:30 today.
            ("call at 1:30", at(&z, 2026, 9, 20, 13, 30)),
            // Bare 11:30 at 10:00 → 11:30 today (am reading is nearer).
            ("call at 11:30", at(&z, 2026, 9, 20, 11, 30)),
        ];
        for (text, want) in cases {
            let r = parse_date_time_in(text, n, &z);
            assert_eq!(start_ms(&r), want, "{text}");
        }
        // Bare 1:30 once 13:30 is past → tomorrow 01:30.
        let r = parse_date_time_in("chat at 1:30", at(&z, 2026, 9, 20, 15, 0), &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 21, 1, 30));
        assert_eq!(
            parse_date_time_in("chat at 1:30", n, &z).unwrap().matched_text,
            "at 1:30"
        );
        // Past month-day → next year.
        let r = parse_date_time_in("dinner jan 5", n, &z);
        assert_eq!(start_ms(&r), at(&z, 2027, 1, 5, 9, 0));
        // Noon already past → tomorrow.
        let r = parse_date_time_in("call at noon", at(&z, 2026, 9, 20, 13, 0), &z);
        assert_eq!(start_ms(&r), at(&z, 2026, 9, 21, 12, 0));
        // Invalid times poison the whole parse (no fallback pattern).
        assert!(parse_date_time_in("call at 25:00", n, &z).is_none());
        assert!(parse_date_time_in("call tomorrow at 13pm", n, &z).is_none());
        assert!(parse_date_time_in("no date here", n, &z).is_none());
        assert!(parse_date_time_in("", n, &z).is_none());
    }

    #[test]
    fn in_n_and_explicit_flag() {
        let z = zone();
        let n = now(&z);
        assert_eq!(
            start_ms(&parse_date_time_in("coffee in 2 hours?", n, &z)),
            n + 2 * 3_600_000
        );
        assert_eq!(
            start_ms(&parse_date_time_in("call in 30 minutes", n, &z)),
            n + 30 * 60_000
        );
        assert_eq!(
            start_ms(&parse_date_time_in("meet in 3 days", n, &z)),
            n + 3 * DAY_MS
        );
        let r = parse_date_time_in("tomorrow 10:30 - 11:30?", n, &z).unwrap();
        assert!(r.time_explicit);
        assert_eq!(start_ms(&Some(r)), at(&z, 2026, 9, 21, 10, 30));
        assert!(!parse_date_time_in("call tomorrow", n, &z).unwrap().time_explicit);
        assert!(!parse_date_time_in("meet tonight", n, &z).unwrap().time_explicit);
        assert!(parse_date_time_in("lunch friday morning", n, &z).unwrap().time_explicit);
        assert!(
            !parse_date_time_in("sync day after tomorrow for 30 min", n, &z)
                .unwrap()
                .time_explicit
        );
    }

    #[test]
    fn meeting_detector_needs_cue_and_datetime() {
        let z = zone();
        let n = now(&z);
        let positives = [
            ("call tomorrow at 1pm?", at(&z, 2026, 9, 21, 13, 0)),
            ("can we talk at noon?", at(&z, 2026, 9, 20, 12, 0)),
            ("lets meet next tuesday 3pm", at(&z, 2026, 9, 29, 15, 0)),
            ("coffee in 2 hours?", n + 2 * 3_600_000),
            ("lunch friday morning", at(&z, 2026, 9, 25, 9, 0)),
            ("zoom at 13:00", at(&z, 2026, 9, 20, 13, 0)),
            ("are you free tomorrow?", at(&z, 2026, 9, 21, 9, 0)),
            ("does friday at 2 work for you?", at(&z, 2026, 9, 25, 9, 0)),
            ("how about thursday morning?", at(&z, 2026, 9, 24, 9, 0)),
            ("quick sync day after tomorrow", at(&z, 2026, 9, 22, 9, 0)),
            ("let's catch up on saturday", at(&z, 2026, 9, 26, 9, 0)),
            ("dinner sep 25 at 7pm?", at(&z, 2026, 9, 25, 19, 0)),
            ("can we do a demo tomorrow at 10am?", at(&z, 2026, 9, 21, 10, 0)),
        ];
        for (text, want) in positives {
            let r = detect_meeting_request_in(text, n, &z);
            assert!(r.is_some(), "flags: {text}");
            let r = r.unwrap();
            assert_eq!(crate::tz::parse_iso_millis(&r.start), Some(want), "{text}");
        }
        for text in [
            "the report is due tomorrow",
            "tomorrow at 1pm?",
            "recall tomorrow at 1pm",
            "happy birthday tomorrow!",
            "the meeting notes from yesterday are attached",
            "call at 25:00",
            "let's catch up next week",
            "money is due friday",
            "i'll call you sometime",
            "lunch was great",
        ] {
            assert!(detect_meeting_request_in(text, n, &z).is_none(), "no flag: {text}");
        }
        assert!(parse_date_time_in("the report is due tomorrow", n, &z).is_some());
        assert_eq!(
            detect_meeting_request_in("call tomorrow at 1pm?", n, &z).unwrap().cue,
            "call"
        );
        assert!(detect_meeting_request_in("", n, &z).is_none());
    }

    #[test]
    fn affirmations() {
        for (text, want) in [
            ("Yes, see you then.", "yes"),
            ("Yes.", "yes"),
            ("yes", "yes"),
            ("SOUNDS GOOD", "sounds good"),
            ("Sounds good", "sounds good"),
            ("works for me", "works for me"),
            ("that works!", "that works"),
            ("perfect", "perfect"),
            ("confirmed", "confirmed"),
            ("looking forward to it", "looking forward to it"),
            ("deal.", "deal"),
            ("ok, see you then", "ok"),
            ("Yes, see you then.\n\nOn Sun, Sep 20, 2026 at 7:58 PM Dan wrote:\n> tomorrow 10:30 - 11:30?", "yes"),
            ("Yes, see you then.\n> tomorrow 10:30 - 11:30?", "yes"),
            ("Yes, see you then.\n-----Original Message-----\nFrom: Dan <dan@x.com>\ntomorrow 10:30 - 11:30?", "yes"),
            ("Hi Dan,\nYes, see you then.", "yes"),
            ("Sounds good.\n\n-- \nDan Smith\nCEO, Example Corp\n+1 555-0100\nsent from somewhere else entirely", "sounds good"),
            ("<div>Yes, see you then.</div><div><br></div><div>Dan</div>", "yes"),
            ("<div><b>Sounds good</b></div><blockquote>tomorrow 10:30 - 11:30?</blockquote>", "sounds good"),
        ] {
            assert_eq!(detect_affirmation(text).as_deref(), Some(want), "{text:?}");
        }
        for text in [
            "On Sun, Sep 20, 2026 at 7:58 PM Dan wrote:\n> let's meet tomorrow at 10:30?\n> yes",
            "> yes",
            "Sounds good, but I can't make it.\n> tomorrow 10:30 - 11:30?",
            "-- \nDan Smith",
            "yes but I can't make it",
            "sounds good, however I have a conflict",
            "Did you send it?",
            "yesterday",
            "the meeting is confirmed for tuesday at 3pm",
            "",
        ] {
            assert_eq!(detect_affirmation(text), None, "{text:?}");
        }
        let long = format!("yes {}", "and ".repeat(30));
        assert_eq!(detect_affirmation(&long), None);
    }
}

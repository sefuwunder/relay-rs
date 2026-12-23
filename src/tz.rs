//! Civil-date conversions and timezone offsets, hand-rolled (minimal-crates
//! rule: no chrono/time crate).
//!
//! The TS code gets timezones from the JS engine: `dates.js` computes in the
//! server's LOCAL zone, and `ical.ts` converts `TZID=` wall times via
//! `Intl.DateTimeFormat`. The Rust equivalent reads the system zoneinfo
//! database (`/usr/share/zoneinfo`, TZif files) — the same data Intl uses on
//! Linux — plus POSIX TZ strings (the TZif footer rule for years past the
//! last recorded transition, and `TZ=` env values). An unknown zone name is
//! an error here; callers mirror the TS `catch { return 0 }` (UTC offset).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

pub const DAY_MS: i64 = 86_400_000;

// ---------- civil calendar (Howard Hinnant's algorithms) ----------

/// Days since 1970-01-01 for a proleptic Gregorian date. `m` 1..=12
/// (callers normalize overflow first); `d` may overflow the month.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400; // [0, 399]
    let mp = if m > 2 { m - 3 } else { m + 9 }; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// (year, month 1..=12, day 1..=31) for days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

/// Weekday for days since epoch: 0 = Sunday .. 6 = Saturday
/// (1970-01-01 was a Thursday).
pub fn weekday_from_days(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

/// Milliseconds since epoch for civil fields read as UTC, with JS
/// `Date.UTC` overflow normalization (month 13 rolls into next year,
/// day 32 rolls into next month, hour 25 rolls, …) but WITHOUT the
/// 1900-offset rule for years 0..=99 (see `js_date_utc`).
pub fn millis_from_civil_utc(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64, ms: i64) -> i64 {
    let y = y + (mo - 1).div_euclid(12);
    let mo = (mo - 1).rem_euclid(12) + 1;
    days_from_civil(y, mo, d) * DAY_MS + ((h * 60 + mi) * 60 + s) * 1000 + ms
}

/// JS `Date.UTC(y, mo-1, d, h, mi, s)`: like `millis_from_civil_utc`, plus
/// years 0..=99 mean 1900..=1999.
pub fn js_date_utc(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
    let y = if (0..=99).contains(&y) { y + 1900 } else { y };
    millis_from_civil_utc(y, mo, d, h, mi, s, 0)
}

/// Split epoch ms into UTC civil fields: (y, mo, d, h, mi, s, ms).
pub fn civil_from_millis_utc(ms: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
    let days = ms.div_euclid(DAY_MS);
    let day_ms = ms.rem_euclid(DAY_MS);
    let (y, mo, d) = civil_from_days(days);
    (
        y,
        mo,
        d,
        day_ms / 3_600_000,
        (day_ms % 3_600_000) / 60_000,
        (day_ms % 60_000) / 1000,
        day_ms % 1000,
    )
}

/// JS `new Date(ms).toISOString()` — `YYYY-MM-DDTHH:MM:SS.mmmZ`, with the
/// expanded signed 6-digit year outside 0000..=9999. `None` outside the JS
/// Date range (±8.64e15 ms), where `toISOString()` throws RangeError.
pub fn iso_from_millis(ms: i64) -> Option<String> {
    if !(-8_640_000_000_000_000..=8_640_000_000_000_000).contains(&ms) {
        return None;
    }
    let (y, mo, d, h, mi, s, milli) = civil_from_millis_utc(ms);
    let year = if (0..=9999).contains(&y) {
        format!("{y:04}")
    } else if y > 9999 {
        format!("+{y:06}")
    } else {
        format!("-{:06}", -y)
    };
    Some(format!(
        "{year}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{milli:03}Z"
    ))
}

/// JS `new Date(str).getTime()` for the ISO shapes Relay stores and emits
/// (`toISOString()` output, date-only, optional offset). `None` = NaN.
/// A datetime with no offset is local wall time in JS; a bare date is UTC.
pub fn parse_iso_millis(s: &str) -> Option<i64> {
    let s = s.trim();
    let b = s.as_bytes();
    // YYYY-MM-DD (also signed 6-digit years from toISOString)
    let (year, rest) = if (b.first() == Some(&b'+') || b.first() == Some(&b'-'))
        && b.len() > 7
        && b[1..7].iter().all(|c| c.is_ascii_digit())
    {
        let y: i64 = s[1..7].parse().ok()?;
        (if b[0] == b'-' { -y } else { y }, &s[7..])
    } else if b.len() >= 4 && b[..4].iter().all(|c| c.is_ascii_digit()) {
        (s[..4].parse::<i64>().ok()?, &s[4..])
    } else {
        return None;
    };
    let rest = rest.strip_prefix('-')?;
    let (mo, rest) = take_ndigits(rest, 2)?;
    let rest = rest.strip_prefix('-')?;
    let (d, rest) = take_ndigits(rest, 2)?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    if rest.is_empty() {
        return Some(millis_from_civil_utc(year, mo, d, 0, 0, 0, 0));
    }
    let rest = rest.strip_prefix(['T', 't', ' '])?;
    let (h, rest) = take_ndigits(rest, 2)?;
    let rest = rest.strip_prefix(':')?;
    let (mi, mut rest) = take_ndigits(rest, 2)?;
    let (mut sec, mut milli) = (0i64, 0i64);
    if let Some(r) = rest.strip_prefix(':') {
        let (sv, r) = take_ndigits(r, 2)?;
        sec = sv;
        rest = r;
        if let Some(r) = rest.strip_prefix('.') {
            let digits: usize = r.bytes().take_while(|c| c.is_ascii_digit()).count();
            if digits == 0 {
                return None;
            }
            let frac = &r[..digits.min(3)];
            milli = frac.parse::<i64>().ok()? * 10i64.pow(3 - frac.len() as u32);
            rest = &r[digits..];
        }
    }
    if h > 24 || mi > 59 || sec > 59 || (h == 24 && (mi != 0 || sec != 0 || milli != 0)) {
        return None;
    }
    let base = millis_from_civil_utc(year, mo, d, h, mi, sec, milli);
    if rest.is_empty() {
        // Local wall time.
        let z = local_zone();
        return Some(z.wall_to_utc_ms(year, mo, d, h, mi, sec) + milli);
    }
    if rest == "Z" || rest == "z" {
        return Some(base);
    }
    let (sign, r) = match rest.strip_prefix('+') {
        Some(r) => (1i64, r),
        None => (-1i64, rest.strip_prefix('-')?),
    };
    let (oh, r) = take_ndigits(r, 2)?;
    let om = if r.is_empty() {
        0
    } else {
        let r = r.strip_prefix(':').unwrap_or(r);
        let (om, r) = take_ndigits(r, 2)?;
        if !r.is_empty() {
            return None;
        }
        om
    };
    if oh > 23 || om > 59 {
        return None;
    }
    Some(base - sign * (oh * 60 + om) * 60_000)
}

fn take_ndigits(s: &str, n: usize) -> Option<(i64, &str)> {
    if s.len() < n || !s.as_bytes()[..n].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    Some((s[..n].parse().ok()?, &s[n..]))
}

// ---------- POSIX TZ rule (TZif footer / TZ env) ----------

#[derive(Clone, Debug)]
enum RuleDay {
    /// Mm.w.d — month, week (1..=5, 5 = last), weekday 0=Sun.
    MonthWeek { month: i64, week: i64, weekday: i64 },
    /// Jn — 1..=365, Feb 29 never counted.
    JulianNoLeap(i64),
    /// n — 0..=365, Feb 29 counted.
    DayOfYear(i64),
}

#[derive(Clone, Debug)]
struct RuleTime {
    day: RuleDay,
    /// Seconds into the day; may be negative or ≥ 86400.
    secs: i64,
    /// 'w' wall (default), 's' standard, 'u' UTC.
    basis: u8,
}

#[derive(Clone, Debug)]
struct PosixRule {
    std_offset_ms: i64, // local - utc
    dst_offset_ms: Option<i64>,
    start: Option<RuleTime>, // std -> dst
    end: Option<RuleTime>,   // dst -> std
}

impl PosixRule {
    fn parse(tz: &str) -> Option<PosixRule> {
        let mut p = PosixParser { s: tz, i: 0 };
        let _std_name = p.name()?;
        let std_offset_ms = -p.offset_secs()? * 1000;
        if p.i >= tz.len() {
            return Some(PosixRule {
                std_offset_ms,
                dst_offset_ms: None,
                start: None,
                end: None,
            });
        }
        let _dst_name = p.name()?;
        let dst_offset_ms = match p.offset_secs() {
            Some(o) => -o * 1000,
            None => std_offset_ms + 3_600_000,
        };
        let (start, end) = if p.eat(',') {
            let start = p.rule_time()?;
            if !p.eat(',') {
                return None;
            }
            let end = p.rule_time()?;
            (Some(start), Some(end))
        } else {
            // DST named with no rule: tzcode falls back to a default rule;
            // use the current US rule as the approximation.
            (
                Some(RuleTime {
                    day: RuleDay::MonthWeek { month: 3, week: 2, weekday: 0 },
                    secs: 2 * 3600,
                    basis: b'w',
                }),
                Some(RuleTime {
                    day: RuleDay::MonthWeek { month: 11, week: 1, weekday: 0 },
                    secs: 2 * 3600,
                    basis: b'w',
                }),
            )
        };
        if p.i != tz.len() {
            return None;
        }
        Some(PosixRule {
            std_offset_ms,
            dst_offset_ms: Some(dst_offset_ms),
            start,
            end,
        })
    }

    /// UTC instant a transition rule fires in `year`. `before_offset_ms` is
    /// the offset in effect before the transition (wall basis).
    fn transition_utc_ms(&self, rule: &RuleTime, year: i64, before_offset_ms: i64) -> i64 {
        let days = match rule.day {
            RuleDay::MonthWeek { month, week, weekday } => {
                let first = days_from_civil(year, month, 1);
                let delta = (weekday - weekday_from_days(first)).rem_euclid(7);
                let mut day = first + delta + (week - 1) * 7;
                // Week 5 = last occurrence: step back if we left the month.
                if civil_from_days(day).1 != month {
                    day -= 7;
                }
                day
            }
            RuleDay::JulianNoLeap(n) => {
                // Day n of a 365-day year mapped onto the real calendar.
                let mut day = days_from_civil(year, 1, 1) + (n - 1);
                if is_leap(year) && n >= 60 {
                    day += 1;
                }
                day
            }
            RuleDay::DayOfYear(n) => days_from_civil(year, 1, 1) + n,
        };
        let wall_ms = days * DAY_MS + rule.secs * 1000;
        let basis_offset = match rule.basis {
            b'u' => 0,
            b's' => self.std_offset_ms,
            _ => before_offset_ms,
        };
        wall_ms - basis_offset
    }

    fn offset_ms_at(&self, utc_ms: i64) -> i64 {
        let (Some(dst), Some(start), Some(end)) = (self.dst_offset_ms, &self.start, &self.end)
        else {
            return self.std_offset_ms;
        };
        // The rule year that governs an instant can straddle Jan 1 (southern
        // hemisphere / large offsets); checking y-1..=y+1 transitions and
        // taking the latest one at or before the instant is exact.
        let (year, ..) = civil_from_millis_utc(utc_ms);
        let mut best: Option<(i64, i64)> = None; // (transition utc, offset after)
        for y in (year - 1)..=(year + 1) {
            for (rule, before, after) in [
                (start, self.std_offset_ms, dst),
                (end, dst, self.std_offset_ms),
            ] {
                let t = self.transition_utc_ms(rule, y, before);
                if t <= utc_ms && best.map(|(bt, _)| t >= bt).unwrap_or(true) {
                    best = Some((t, after));
                }
            }
        }
        best.map(|(_, o)| o).unwrap_or(self.std_offset_ms)
    }
}

struct PosixParser<'a> {
    s: &'a str,
    i: usize,
}

impl<'a> PosixParser<'a> {
    fn peek(&self) -> Option<u8> {
        self.s.as_bytes().get(self.i).copied()
    }
    fn eat(&mut self, c: char) -> bool {
        if self.peek() == Some(c as u8) {
            self.i += 1;
            true
        } else {
            false
        }
    }
    /// Zone abbreviation: 3+ alpha chars, or `<...>` (may hold digits/signs).
    fn name(&mut self) -> Option<String> {
        if self.eat('<') {
            let start = self.i;
            while let Some(c) = self.peek() {
                if c == b'>' {
                    let name = self.s[start..self.i].to_string();
                    self.i += 1;
                    return if name.is_empty() { None } else { Some(name) };
                }
                self.i += 1;
            }
            return None;
        }
        let start = self.i;
        while self.peek().map(|c| c.is_ascii_alphabetic()).unwrap_or(false) {
            self.i += 1;
        }
        if self.i - start >= 3 {
            Some(self.s[start..self.i].to_string())
        } else {
            self.i = start;
            None
        }
    }
    /// `[+-]hh[:mm[:ss]]` — the value added to local time to get UTC.
    fn offset_secs(&mut self) -> Option<i64> {
        let save = self.i;
        let sign = if self.eat('-') {
            -1
        } else {
            self.eat('+');
            1
        };
        let h = self.number()?;
        if h > 24 {
            self.i = save;
            return None;
        }
        let mut secs = h * 3600;
        if self.eat(':') {
            let m = self.number()?;
            if m > 59 {
                self.i = save;
                return None;
            }
            secs += m * 60;
            if self.eat(':') {
                let s = self.number()?;
                if s > 59 {
                    self.i = save;
                    return None;
                }
                secs += s;
            }
        }
        Some(sign * secs)
    }
    fn number(&mut self) -> Option<i64> {
        let start = self.i;
        while self.peek().map(|c| c.is_ascii_digit()).unwrap_or(false) {
            self.i += 1;
        }
        if self.i == start {
            return None;
        }
        self.s[start..self.i].parse().ok()
    }
    fn rule_time(&mut self) -> Option<RuleTime> {
        let day = if self.eat('M') {
            let month = self.number()?;
            if !self.eat('.') {
                return None;
            }
            let week = self.number()?;
            if !self.eat('.') {
                return None;
            }
            let weekday = self.number()?;
            if !(1..=12).contains(&month) || !(1..=5).contains(&week) || weekday > 6 {
                return None;
            }
            RuleDay::MonthWeek { month, week, weekday }
        } else if self.eat('J') {
            let n = self.number()?;
            if !(1..=365).contains(&n) {
                return None;
            }
            RuleDay::JulianNoLeap(n)
        } else {
            let n = self.number()?;
            if n > 365 {
                return None;
            }
            RuleDay::DayOfYear(n)
        };
        let (secs, basis) = if self.eat('/') {
            let secs = self.offset_secs()?;
            // Rule times run -167..=167 hours in the extended format.
            if secs.abs() > 167 * 3600 {
                return None;
            }
            let basis = match self.peek() {
                Some(b's') => {
                    self.i += 1;
                    b's'
                }
                Some(b'u') | Some(b'g') | Some(b'z') => {
                    self.i += 1;
                    b'u'
                }
                _ => b'w',
            };
            (secs, basis)
        } else {
            (2 * 3600, b'w')
        };
        Some(RuleTime { day, secs, basis })
    }
}

// ---------- TZif zone files ----------

#[derive(Clone, Debug)]
struct TtInfo {
    offset_secs: i32,
    is_dst: bool,
}

#[derive(Clone, Debug)]
enum ZoneKind {
    Fixed(i64),
    Posix(PosixRule),
    Tzif {
        /// (transition utc secs, type index), ascending.
        transitions: Vec<(i64, usize)>,
        types: Vec<TtInfo>,
        footer: Option<PosixRule>,
    },
}

#[derive(Clone, Debug)]
pub struct Zone {
    kind: ZoneKind,
}

impl Zone {
    pub fn utc() -> Zone {
        Zone { kind: ZoneKind::Fixed(0) }
    }
    pub fn fixed_offset_ms(offset_ms: i64) -> Zone {
        Zone { kind: ZoneKind::Fixed(offset_ms) }
    }

    /// Local - UTC offset in ms at a UTC instant.
    pub fn offset_ms_at(&self, utc_ms: i64) -> i64 {
        match &self.kind {
            ZoneKind::Fixed(o) => *o,
            ZoneKind::Posix(r) => r.offset_ms_at(utc_ms),
            ZoneKind::Tzif { transitions, types, footer } => {
                if types.is_empty() {
                    return 0;
                }
                let secs = utc_ms.div_euclid(1000);
                match transitions.binary_search_by(|(t, _)| t.cmp(&secs)) {
                    Ok(idx) => types[transitions[idx].1].offset_secs as i64 * 1000,
                    Err(0) => {
                        // Before the first transition: first standard type,
                        // else the first type (tzcode's rule).
                        let t = types
                            .iter()
                            .find(|t| !t.is_dst)
                            .unwrap_or(&types[0]);
                        t.offset_secs as i64 * 1000
                    }
                    Err(idx) if idx >= transitions.len() => {
                        // Past the last recorded transition the footer rule
                        // governs (when the file carries one).
                        if let Some(rule) = footer {
                            rule.offset_ms_at(utc_ms)
                        } else {
                            types[transitions[transitions.len() - 1].1].offset_secs as i64
                                * 1000
                        }
                    }
                    Err(idx) => types[transitions[idx - 1].1].offset_secs as i64 * 1000,
                }
            }
        }
    }

    /// Wall-clock fields in this zone -> epoch ms. Two passes, exactly the
    /// `tzWallToUtc` algorithm in ical.ts (DST edges settle on the second).
    pub fn wall_to_utc_ms(&self, y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> i64 {
        let wall = millis_from_civil_utc(y, mo, d, h, mi, s, 0);
        let mut guess = wall;
        for _ in 0..2 {
            guess = wall - self.offset_ms_at(guess);
        }
        guess
    }

    /// Local civil fields at a UTC instant: (y, mo, d, h, mi, s, ms).
    pub fn local_parts(&self, utc_ms: i64) -> (i64, i64, i64, i64, i64, i64, i64) {
        civil_from_millis_utc(utc_ms + self.offset_ms_at(utc_ms))
    }

    /// Local weekday at a UTC instant: 0 = Sunday.
    pub fn local_weekday(&self, utc_ms: i64) -> i64 {
        let local = utc_ms + self.offset_ms_at(utc_ms);
        weekday_from_days(local.div_euclid(DAY_MS))
    }
}

fn be_u32(b: &[u8], at: usize) -> Option<usize> {
    let v = u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?);
    Some(v as usize)
}

/// Parse a TZif file (v1/v2/v3/v4). Returns None on anything malformed.
fn parse_tzif(data: &[u8]) -> Option<Zone> {
    if data.len() < 44 || &data[0..4] != b"TZif" {
        return None;
    }
    let version = data[4];
    // Counts: isut, isstd, leap, time, type, char.
    let counts = |off: usize| -> Option<[usize; 6]> {
        let mut c = [0usize; 6];
        for (i, slot) in c.iter_mut().enumerate() {
            *slot = be_u32(data, off + 20 + i * 4)?;
        }
        Some(c)
    };
    let block_len = |c: &[usize; 6], wide: bool| -> usize {
        let tsz = if wide { 8 } else { 4 };
        c[3] * tsz + c[3] + c[4] * 6 + c[5] + c[2] * (tsz + 4) + c[1] + c[0]
    };
    let c1 = counts(0)?;
    let (counts, start, wide) = if version == 0 || version == b'1' {
        (c1, 44, false)
    } else {
        let v2_off = 44 + block_len(&c1, false);
        if data.len() < v2_off + 44 || &data[v2_off..v2_off + 4] != b"TZif" {
            return None;
        }
        (counts(v2_off)?, v2_off + 44, true)
    };
    let [_, _, leap, timecnt, typecnt, charcnt] = counts;
    let mut p = start;
    let mut transitions = Vec::with_capacity(timecnt);
    let mut raw_times = Vec::with_capacity(timecnt);
    for _ in 0..timecnt {
        let t = if wide {
            i64::from_be_bytes(data.get(p..p + 8)?.try_into().ok()?)
        } else {
            i32::from_be_bytes(data.get(p..p + 4)?.try_into().ok()?) as i64
        };
        raw_times.push(t);
        p += if wide { 8 } else { 4 };
    }
    for t in raw_times {
        let idx = *data.get(p)? as usize;
        p += 1;
        transitions.push((t, idx));
    }
    let mut types = Vec::with_capacity(typecnt);
    for _ in 0..typecnt {
        let offset_secs = i32::from_be_bytes(data.get(p..p + 4)?.try_into().ok()?);
        let is_dst = *data.get(p + 4)? != 0;
        types.push(TtInfo { offset_secs, is_dst });
        p += 6;
    }
    if types.is_empty() || transitions.iter().any(|(_, i)| *i >= types.len()) {
        return None;
    }
    p += charcnt + leap * (if wide { 12 } else { 8 }) + counts[1] + counts[0];
    // Footer: \n POSIX-TZ \n
    let footer = if wide {
        let rest = data.get(p..)?;
        let text = std::str::from_utf8(rest).ok()?;
        let inner = text.strip_prefix('\n').and_then(|t| t.strip_suffix('\n'))?;
        if inner.is_empty() {
            None
        } else {
            PosixRule::parse(inner)
        }
    } else {
        None
    };
    Some(Zone {
        kind: ZoneKind::Tzif { transitions, types, footer },
    })
}

fn zoneinfo_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    if let Ok(d) = std::env::var("TZDIR") {
        if !d.is_empty() {
            dirs.push(d);
        }
    }
    for d in ["/usr/share/zoneinfo", "/usr/share/lib/zoneinfo", "/etc/zoneinfo"] {
        dirs.push(d.to_string());
    }
    dirs
}

/// Load a named IANA zone from the system zoneinfo database, cached.
/// `None` for unknown/invalid names (the TS Intl-throws case).
pub fn load_zone(name: &str) -> Option<Arc<Zone>> {
    // A TZID is data from a calendar file: never let it walk the filesystem.
    if name.is_empty()
        || name.starts_with('/')
        || name.split('/').any(|seg| seg == ".." || seg.is_empty())
        || name.contains('\\')
    {
        return None;
    }
    static CACHE: OnceLock<Mutex<HashMap<String, Option<Arc<Zone>>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().unwrap().get(name) {
        return hit.clone();
    }
    let mut found = None;
    for dir in zoneinfo_dirs() {
        let path = format!("{dir}/{name}");
        if let Ok(data) = std::fs::read(&path) {
            found = parse_tzif(&data).map(Arc::new);
            break;
        }
    }
    cache
        .lock()
        .unwrap()
        .insert(name.to_string(), found.clone());
    found
}

/// The server's local zone, mirroring the JS engine: `TZ` env (IANA name,
/// absolute path, or POSIX rule), else `/etc/localtime`, else UTC.
pub fn local_zone() -> Arc<Zone> {
    static LOCAL: OnceLock<Arc<Zone>> = OnceLock::new();
    LOCAL
        .get_or_init(|| {
            if let Ok(tz) = std::env::var("TZ") {
                let tz = tz.strip_prefix(':').unwrap_or(&tz);
                if !tz.is_empty() {
                    if tz.starts_with('/') {
                        if let Ok(data) = std::fs::read(tz) {
                            if let Some(z) = parse_tzif(&data) {
                                return Arc::new(z);
                            }
                        }
                    } else if let Some(z) = load_zone(tz) {
                        return z;
                    } else if let Some(rule) = PosixRule::parse(tz) {
                        return Arc::new(Zone { kind: ZoneKind::Posix(rule) });
                    }
                    // Invalid TZ: JS engines fall back to UTC.
                    return Arc::new(Zone::utc());
                }
            }
            if let Ok(data) = std::fs::read("/etc/localtime") {
                if let Some(z) = parse_tzif(&data) {
                    return Arc::new(z);
                }
            }
            Arc::new(Zone::utc())
        })
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ny() -> Arc<Zone> {
        load_zone("America/New_York").expect("zoneinfo present in lab")
    }

    #[test]
    fn civil_round_trips_and_js_overflow() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(weekday_from_days(0), 4); // Thursday
        for (y, m, d) in [(2026, 9, 20), (2000, 2, 29), (1900, 3, 1), (2024, 12, 31)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
        // Date.UTC overflow: month 13, day 32, hour 25 all roll forward.
        assert_eq!(
            js_date_utc(2026, 13, 1, 0, 0, 0),
            millis_from_civil_utc(2027, 1, 1, 0, 0, 0, 0)
        );
        assert_eq!(
            js_date_utc(2026, 1, 32, 25, 0, 0),
            millis_from_civil_utc(2026, 2, 2, 1, 0, 0, 0)
        );
        // Years 0..=99 mean 1900..=1999 in Date.UTC.
        assert_eq!(
            js_date_utc(99, 1, 1, 0, 0, 0),
            millis_from_civil_utc(1999, 1, 1, 0, 0, 0, 0)
        );
        assert_eq!(iso_from_millis(0).unwrap(), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_from_millis(millis_from_civil_utc(2026, 9, 18, 18, 0, 0, 0)).unwrap(),
            "2026-09-18T18:00:00.000Z"
        );
        assert!(iso_from_millis(8_640_000_000_000_001).is_none());
    }

    #[test]
    fn parse_iso_shapes() {
        assert_eq!(
            parse_iso_millis("2026-09-22T17:00:00.000Z"),
            Some(millis_from_civil_utc(2026, 9, 22, 17, 0, 0, 0))
        );
        assert_eq!(
            parse_iso_millis("2026-09-22"),
            Some(millis_from_civil_utc(2026, 9, 22, 0, 0, 0, 0))
        );
        assert_eq!(
            parse_iso_millis("2026-09-22T17:00:00+02:00"),
            Some(millis_from_civil_utc(2026, 9, 22, 15, 0, 0, 0))
        );
        assert_eq!(parse_iso_millis("bogus"), None);
        assert_eq!(parse_iso_millis("2026-13-01T00:00:00Z"), None);
    }

    #[test]
    fn new_york_offsets_and_wall_conversion() {
        let z = ny();
        // September: EDT (UTC-4). January: EST (UTC-5).
        let sep = millis_from_civil_utc(2026, 9, 18, 12, 0, 0, 0);
        let jan = millis_from_civil_utc(2026, 1, 18, 12, 0, 0, 0);
        assert_eq!(z.offset_ms_at(sep), -4 * 3_600_000);
        assert_eq!(z.offset_ms_at(jan), -5 * 3_600_000);
        // 14:00 wall in September = 18:00Z (calendar-check.ts expectation).
        assert_eq!(
            z.wall_to_utc_ms(2026, 9, 18, 14, 0, 0),
            millis_from_civil_utc(2026, 9, 18, 18, 0, 0, 0)
        );
        // Past the recorded transitions the POSIX footer still applies:
        // July 2045 is EDT.
        let future = millis_from_civil_utc(2045, 7, 1, 12, 0, 0, 0);
        assert_eq!(z.offset_ms_at(future), -4 * 3_600_000);
        let future_winter = millis_from_civil_utc(2045, 1, 1, 12, 0, 0, 0);
        assert_eq!(z.offset_ms_at(future_winter), -5 * 3_600_000);
        assert!(load_zone("Nope/Nowhere").is_none());
        assert!(load_zone("../etc/passwd").is_none());
    }

    #[test]
    fn posix_rule_parsing() {
        let r = PosixRule::parse("EST5EDT,M3.2.0,M11.1.0").unwrap();
        let sep = millis_from_civil_utc(2026, 9, 18, 12, 0, 0, 0);
        let jan = millis_from_civil_utc(2026, 1, 18, 12, 0, 0, 0);
        assert_eq!(r.offset_ms_at(sep), -4 * 3_600_000);
        assert_eq!(r.offset_ms_at(jan), -5 * 3_600_000);
        // Southern hemisphere: DST over the new year.
        let s = PosixRule::parse("AEST-10AEDT,M10.1.0,M4.1.0/3").unwrap();
        assert_eq!(s.offset_ms_at(jan), 11 * 3_600_000);
        assert_eq!(s.offset_ms_at(sep), 10 * 3_600_000);
        // Fixed offset, no DST.
        let f = PosixRule::parse("JST-9").unwrap();
        assert_eq!(f.offset_ms_at(sep), 9 * 3_600_000);
        assert!(PosixRule::parse("EST").is_none());
        assert!(PosixRule::parse("5EST").is_none());
    }
}

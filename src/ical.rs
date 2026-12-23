//! Minimal RFC 5545 calendar support for invitations: build request ICS
//! and parse inbound ICS — port of `src/ical.ts`, zero dependencies beyond
//! the system zoneinfo database (see `tz.rs`) for `TZID=` wall times,
//! where the TS uses `Intl.DateTimeFormat` and falls back to a 0 offset
//! for a zone it doesn't know.

use crate::db::{now_millis, uid as random_uuid};
use crate::tz::{
    civil_from_millis_utc, iso_from_millis, js_date_utc, load_zone, parse_iso_millis,
    weekday_from_days, DAY_MS,
};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CalAttendee {
    pub email: String,
    pub cn: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct CalEvent {
    pub uid: String,
    pub summary: String,
    /// ISO UTC timestamps.
    pub dtstart: String,
    pub dtend: String,
    pub location: String,
    pub description: String,
    /// Organizer email (mailto: stripped), "" when the event names none.
    pub organizer: String,
    pub method: String,
    pub attendees: Vec<CalAttendee>,
    /// STATUS value (e.g. CONFIRMED, CANCELLED), uppercased, "" when absent.
    pub status: String,
    /// Raw RRULE value, "" when the event does not repeat.
    pub rrule: String,
    /// True when DTSTART was a bare date (all-day event).
    #[serde(rename = "allDay")]
    pub all_day: bool,
}

/// `${Date.now().toString(36)}.${Math.random().toString(36).slice(2, 12)}@relay`
pub fn new_event_uid() -> String {
    fn base36(mut n: u128) -> String {
        if n == 0 {
            return "0".to_string();
        }
        let mut out = Vec::new();
        while n > 0 {
            let d = (n % 36) as u8;
            out.push(if d < 10 { b'0' + d } else { b'a' + d - 10 });
            n /= 36;
        }
        out.reverse();
        String::from_utf8(out).unwrap()
    }
    // Random fraction digits, like Math.random().toString(36).slice(2, 12).
    let uuid = random_uuid();
    let rand = u128::from_str_radix(&uuid.replace('-', "")[..16], 16).unwrap_or(0);
    let frac = format!("{:0>10}", base36(rand % 36u128.pow(10)));
    format!("{}.{}@relay", base36(now_millis().max(0) as u128), &frac[..10])
}

/// Date -> ICS UTC timestamp: 20260917T120000Z. The TS formats the year
/// unpadded (`${d.getUTCFullYear()}`); years Relay sees are 4-digit.
fn ics_date(ms: i64) -> String {
    let (y, mo, d, h, mi, s, _) = civil_from_millis_utc(ms);
    format!("{y}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

fn esc_text(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('\n', "\\n")
        .replace(';', "\\;")
        .replace(',', "\\,")
}

pub fn unesc_text(s: &str) -> String {
    // Sequential like the TS chain: \\n (any case), \\;, \\,, \\\\.
    let mut chars = s.chars().peekable();
    // First pass only handles \n/\N; the later passes run on its output.
    let mut stage = String::with_capacity(s.len());
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('n') | Some('N')) {
            chars.next();
            stage.push('\n');
        } else {
            stage.push(c);
        }
    }
    stage.replace("\\;", ";").replace("\\,", ",").replace("\\\\", "\\")
}

/// Fold a content line past 75 (JS string length = UTF-16 code units).
fn fold_line(line: &str) -> String {
    let units = |s: &str| s.encode_utf16().count();
    if units(line) <= 75 {
        return line.to_string();
    }
    // Slice by UTF-16 units without splitting a character (JS can split a
    // surrogate pair; the resulting lone surrogate can't be represented
    // here and no real summary folds mid-emoji).
    fn take_units(s: &str, n: usize) -> (&str, &str) {
        let mut count = 0;
        for (i, c) in s.char_indices() {
            if count + c.len_utf16() > n {
                return (&s[..i], &s[i..]);
            }
            count += c.len_utf16();
        }
        (s, "")
    }
    let (head, mut rest) = take_units(line, 75);
    let mut out = head.to_string();
    while !rest.is_empty() {
        let (chunk, tail) = take_units(rest, 74);
        out.push_str("\r\n ");
        out.push_str(chunk);
        rest = tail;
    }
    out
}

#[derive(Clone, Debug, Default)]
pub struct BuildIcsOpts {
    pub uid: String,
    pub summary: String,
    /// Epoch ms (the TS takes Date objects).
    pub starts_at: i64,
    pub ends_at: i64,
    pub location: Option<String>,
    pub description: Option<String>,
    pub organizer: Option<String>,
    pub organizer_name: Option<String>,
    /// Attendees: plain emails, or (email, partstat) when a PARTSTAT is
    /// needed (RSVP). `partstat: None` = plain attendee line.
    pub attendees: Vec<(String, Option<String>)>,
    /// "REQUEST" (default) | "REPLY" | "CANCEL".
    pub method: Option<String>,
}

/// Build a VCALENDAR invitation (METHOD:REQUEST by default).
pub fn build_ics(o: &BuildIcsOpts) -> String {
    let method = o.method.as_deref().unwrap_or("REQUEST");
    let mut lines = vec![
        "BEGIN:VCALENDAR".to_string(),
        "PRODID:-//relay//calendar//EN".to_string(),
        "VERSION:2.0".to_string(),
        format!("METHOD:{method}"),
        "BEGIN:VEVENT".to_string(),
        format!("UID:{}", o.uid),
        format!("DTSTAMP:{}", ics_date(now_millis())),
        format!("DTSTART:{}", ics_date(o.starts_at)),
        format!("DTEND:{}", ics_date(o.ends_at)),
        format!("SUMMARY:{}", esc_text(&o.summary)),
    ];
    if let Some(location) = o.location.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("LOCATION:{}", esc_text(location)));
    }
    if let Some(description) = o.description.as_deref().filter(|s| !s.is_empty()) {
        lines.push(format!("DESCRIPTION:{}", esc_text(description)));
    }
    if let Some(organizer) = o.organizer.as_deref().filter(|s| !s.is_empty()) {
        let cn = match o.organizer_name.as_deref().filter(|s| !s.is_empty()) {
            Some(name) => format!(";CN={}", esc_text(name)),
            None => String::new(),
        };
        lines.push(format!("ORGANIZER{cn}:mailto:{organizer}"));
    }
    for (email, partstat) in &o.attendees {
        let ps = match partstat {
            Some(p) => format!(";PARTSTAT={p}"),
            None => String::new(),
        };
        lines.push(format!("ATTENDEE;CN={}{ps}:mailto:{email}", esc_text(email)));
    }
    lines.push("END:VEVENT".to_string());
    lines.push("END:VCALENDAR".to_string());
    let folded: Vec<String> = lines.iter().map(|l| fold_line(l)).collect();
    folded.join("\r\n") + "\r\n"
}

/// Wall-clock time in a TZID zone -> ISO UTC. Two passes for DST edges.
/// Unknown zone -> offset 0, the TS `catch` behavior.
pub fn tz_wall_to_utc(tz: &str, y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> String {
    let wall = crate::tz::millis_from_civil_utc(y, mo, d, h, mi, s, 0);
    let ms = match load_zone(tz) {
        Some(zone) => zone.wall_to_utc_ms(y, mo, d, h, mi, s),
        None => wall,
    };
    iso_from_millis(ms).unwrap_or_default()
}

/// Parse an ICS date value (+ its params) to ISO UTC. "" when unparseable.
/// DT_RE: ^(\d{4})(\d{2})(\d{2})(?:T(\d{2})(\d{2})(\d{2})?)?(Z?)$
pub fn parse_ics_date(params: &str, value: &str) -> String {
    let b = value.as_bytes();
    let digits = |a: usize, n: usize| -> Option<i64> {
        if b.len() < a + n || !b[a..a + n].iter().all(|c| c.is_ascii_digit()) {
            return None;
        }
        value[a..a + n].parse().ok()
    };
    let (Some(y), Some(mo), Some(d)) = (digits(0, 4), digits(4, 2), digits(6, 2)) else {
        return String::new();
    };
    let mut i = 8;
    let (mut h, mut mi, mut s) = (0i64, 0i64, 0i64);
    let mut has_time = false;
    if b.get(i) == Some(&b'T') {
        has_time = true;
        let (Some(hh), Some(mm)) = (digits(i + 1, 2), digits(i + 3, 2)) else {
            return String::new();
        };
        h = hh;
        mi = mm;
        i += 5;
        if let Some(ss) = digits(i, 2) {
            s = ss;
            i += 2;
        }
    }
    let z = b.get(i) == Some(&b'Z');
    if z {
        i += 1;
    }
    if i != b.len() {
        return String::new();
    }
    let tzid = find_param(params, "TZID");
    if z || !has_time {
        // UTC instant, or an all-day date (midnight UTC).
        return iso_from_millis(js_date_utc(y, mo, d, h, mi, s)).unwrap_or_default();
    }
    if let Some(tzid) = tzid {
        return tz_wall_to_utc(&tzid, y, mo, d, h, mi, s);
    }
    // Floating wall time: keep as UTC.
    iso_from_millis(js_date_utc(y, mo, d, h, mi, s)).unwrap_or_default()
}

/// `/TZID=([^;:]+)/i` over the params string.
fn find_param(params: &str, name: &str) -> Option<String> {
    let lower = params.to_ascii_lowercase();
    let needle = format!("{}=", name.to_ascii_lowercase());
    let at = lower.find(&needle)? + needle.len();
    let rest = &params[at..];
    let end = rest.find([';', ':']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    Some(rest[..end].to_string())
}

/// Parse every VEVENT in an ICS document. Never throws.
pub fn parse_ics(text: &str) -> Vec<CalEvent> {
    let mut out = Vec::new();
    // split(/\r\n|\n|\r/)
    let mut raw: Vec<&str> = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\r' || bytes[i] == b'\n' {
            raw.push(&text[start..i]);
            if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                i += 1;
            }
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    raw.push(&text[start..]);
    // Unfold continuation lines.
    let mut lines: Vec<String> = Vec::new();
    for ln in raw {
        if (ln.starts_with(' ') || ln.starts_with('\t')) && !lines.is_empty() {
            let last = lines.last_mut().unwrap();
            last.push_str(&ln[1..]);
        } else {
            lines.push(ln.to_string());
        }
    }

    let mut method = String::new();
    let mut cur: Option<HashMap<String, String>> = None;
    let mut attendees: Vec<CalAttendee> = Vec::new();
    for ln in &lines {
        let Some(ci) = ln.find(':') else { continue };
        let head = &ln[..ci];
        let value = &ln[ci + 1..];
        let prop_raw = head.split(';').next().unwrap_or("");
        let prop = prop_raw.trim().to_ascii_uppercase();
        let params = &head[prop_raw.len()..];
        if prop == "METHOD" && cur.is_none() {
            method = value.trim().to_ascii_uppercase();
        } else if prop == "BEGIN" && value.trim().eq_ignore_ascii_case("VEVENT") {
            cur = Some(HashMap::new());
            attendees = Vec::new();
        } else if prop == "END" && value.trim().eq_ignore_ascii_case("VEVENT") {
            if let Some(cur) = cur.take() {
                if let Some(start) = cur.get("dtstart").filter(|s| !s.is_empty()) {
                    let start = start.clone();
                    let all_day = cur
                        .get("dtstartRaw")
                        .map(|r| r.len() == 8 && r.bytes().all(|c| c.is_ascii_digit()))
                        .unwrap_or(false);
                    let end = match cur.get("dtend").filter(|s| !s.is_empty()) {
                        Some(e) => e.clone(),
                        None => {
                            // Default: +1 day for all-day, +1 hour otherwise.
                            let start_ms = parse_iso_millis(&start).unwrap_or(0);
                            let add = if all_day { 86_400 } else { 3_600 } * 1000;
                            iso_from_millis(start_ms + add).unwrap_or_default()
                        }
                    };
                    out.push(CalEvent {
                        uid: cur.get("uid").cloned().unwrap_or_default(),
                        summary: cur
                            .get("summary")
                            .filter(|s| !s.is_empty())
                            .cloned()
                            .unwrap_or_else(|| "(no title)".to_string()),
                        dtstart: start,
                        dtend: end,
                        location: cur.get("location").cloned().unwrap_or_default(),
                        description: cur.get("description").cloned().unwrap_or_default(),
                        organizer: cur.get("organizer").cloned().unwrap_or_default(),
                        method: if method.is_empty() {
                            "REQUEST".to_string()
                        } else {
                            method.clone()
                        },
                        attendees: std::mem::take(&mut attendees),
                        status: cur
                            .get("status")
                            .map(|s| s.to_ascii_uppercase())
                            .unwrap_or_default(),
                        rrule: cur.get("rrule").cloned().unwrap_or_default(),
                        all_day,
                    });
                }
            }
            attendees = Vec::new();
        } else if let Some(cur) = cur.as_mut() {
            match prop.as_str() {
                "UID" => {
                    cur.insert("uid".into(), value.trim().to_string());
                }
                "SUMMARY" => {
                    cur.insert("summary".into(), unesc_text(value));
                }
                "DTSTART" => {
                    cur.insert("dtstartRaw".into(), value.trim().to_string());
                    cur.insert("dtstart".into(), parse_ics_date(params, value.trim()));
                }
                "DTEND" => {
                    cur.insert("dtend".into(), parse_ics_date(params, value.trim()));
                }
                "LOCATION" => {
                    cur.insert("location".into(), unesc_text(value));
                }
                "DESCRIPTION" => {
                    cur.insert("description".into(), unesc_text(value));
                }
                "ORGANIZER" => {
                    cur.insert("organizer".into(), strip_mailto(value.trim()));
                }
                "STATUS" => {
                    cur.insert("status".into(), value.trim().to_string());
                }
                "RRULE" => {
                    cur.insert("rrule".into(), value.trim().to_string());
                }
                "ATTENDEE" => {
                    let email = strip_mailto(value.trim());
                    // /CN=("[^"]*"|[^;:]*)/i
                    let mut cn = String::new();
                    if let Some(at) = params.to_ascii_lowercase().find("cn=") {
                        let rest = &params[at + 3..];
                        if let Some(quoted) = rest.strip_prefix('"') {
                            if let Some(end) = quoted.find('"') {
                                cn = quoted[..end].to_string();
                            }
                        } else {
                            let end = rest.find([';', ':']).unwrap_or(rest.len());
                            cn = rest[..end].to_string();
                        }
                    }
                    attendees.push(CalAttendee { email, cn: unesc_text(&cn) });
                }
                _ => {}
            }
        }
    }
    out
}

fn strip_mailto(s: &str) -> String {
    if s.len() >= 7 && s[..7].eq_ignore_ascii_case("mailto:") {
        s[7..].to_string()
    } else {
        s.to_string()
    }
}

/// One expanded instance of a (possibly recurring) event. ISO UTC.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct IcsOccurrence {
    pub start: String,
    pub end: String,
}

/// Maximum occurrences expanded from one RRULE — a sanity cap.
pub const MAX_RRULE_OCCURRENCES: usize = 200;

const WEEKDAYS: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];

/// JS parseInt(s, 10): leading whitespace, sign, digit run; NaN if none.
fn js_parse_int(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let (sign, s) = match s.strip_prefix('-') {
        Some(r) => (-1i64, r),
        None => (1, s.strip_prefix('+').unwrap_or(s)),
    };
    let digits: usize = s.bytes().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    Some(sign * s[..digits].parse::<i64>().unwrap_or(i64::MAX / 4))
}

/// Expand a basic RRULE (FREQ=DAILY or FREQ=WEEKLY, with optional
/// INTERVAL/COUNT/UNTIL/BYDAY) into concrete occurrences.
/// Unknown or unsupported rules yield just the base occurrence.
/// Never throws; always capped at MAX_RRULE_OCCURRENCES.
pub fn expand_recurrence(dtstart: &str, dtend: &str, rrule: &str) -> Vec<IcsOccurrence> {
    let base = IcsOccurrence {
        start: dtstart.to_string(),
        end: dtend.to_string(),
    };
    let (Some(start_ms), Some(end_ms)) = (parse_iso_millis(dtstart), parse_iso_millis(dtend))
    else {
        return vec![base];
    };
    if rrule.is_empty() || end_ms <= start_ms {
        return vec![base];
    }
    let mut parts: HashMap<String, String> = HashMap::new();
    for kv in rrule.split(';') {
        if let Some(i) = kv.find('=') {
            if i > 0 {
                parts.insert(
                    kv[..i].trim().to_ascii_uppercase(),
                    kv[i + 1..].trim().to_ascii_uppercase(),
                );
            }
        }
    }
    let freq = parts.get("FREQ").map(|s| s.as_str()).unwrap_or("");
    if freq != "DAILY" && freq != "WEEKLY" {
        return vec![base];
    }
    let interval = js_parse_int(parts.get("INTERVAL").map(|s| s.as_str()).unwrap_or("1"))
        .filter(|n| *n != 0)
        .unwrap_or(1)
        .max(1);
    let count = match parts.get("COUNT") {
        Some(c) => js_parse_int(c).unwrap_or(0).max(0),
        None => 0,
    };
    let mut until_ms: i64 = 0;
    if let Some(until) = parts.get("UNTIL") {
        if until.len() == 8 && until.bytes().all(|c| c.is_ascii_digit()) {
            // Date-only UNTIL is inclusive through the end of that day.
            let y: i64 = until[..4].parse().unwrap_or(0);
            let mo: i64 = until[4..6].parse().unwrap_or(0);
            let d: i64 = until[6..8].parse().unwrap_or(0);
            until_ms = js_date_utc(y, mo, d, 0, 0, 0) + DAY_MS - 1;
        } else {
            let u = parse_ics_date("", until);
            until_ms = if u.is_empty() {
                0
            } else {
                parse_iso_millis(&u).unwrap_or(0)
            };
        }
    }
    let duration_ms = end_ms - start_ms;
    let mut out: Vec<IcsOccurrence> = Vec::new();
    let push = |out: &mut Vec<IcsOccurrence>, ms: i64| {
        if out.len() >= MAX_RRULE_OCCURRENCES {
            return;
        }
        out.push(IcsOccurrence {
            start: iso_from_millis(ms).unwrap_or_default(),
            end: iso_from_millis(ms + duration_ms).unwrap_or_default(),
        });
    };

    if freq == "DAILY" {
        let mut ms = start_ms;
        let mut i: i64 = 0;
        let step = interval * DAY_MS;
        while out.len() < MAX_RRULE_OCCURRENCES {
            if count != 0 && i >= count {
                break;
            }
            if until_ms != 0 && ms > until_ms {
                break;
            }
            push(&mut out, ms);
            i += 1;
            ms += step;
            if count == 0 && until_ms == 0 {
                break; // unbounded without a bound would loop forever
            }
        }
        return if out.is_empty() { vec![base] } else { out };
    }

    // WEEKLY: walk day by day; a day qualifies when its week block matches
    // the interval and its weekday is listed (default: the start's weekday).
    let start_weekday = WEEKDAYS[weekday_from_days(start_ms.div_euclid(DAY_MS)) as usize];
    let byday: Vec<String> = parts
        .get("BYDAY")
        .map(|s| s.as_str())
        .unwrap_or(start_weekday)
        .split(',')
        .map(|d| d.trim().to_string())
        .filter(|d| !d.is_empty())
        .collect();
    let max_walk = MAX_RRULE_OCCURRENCES as i64 * interval * 7 + 7;
    let mut added: i64 = 0;
    let mut d: i64 = 0;
    while d < max_walk && out.len() < MAX_RRULE_OCCURRENCES {
        let ms = start_ms + d * DAY_MS;
        if until_ms != 0 && ms > until_ms {
            break;
        }
        if count != 0 && added >= count {
            break;
        }
        let wk = d / 7;
        if wk % interval == 0
            && byday
                .iter()
                .any(|day| day == WEEKDAYS[weekday_from_days(ms.div_euclid(DAY_MS)) as usize])
        {
            push(&mut out, ms);
            added += 1;
            if count == 0 && until_ms == 0 {
                break; // unbounded — one occurrence, like DAILY
            }
        }
        d += 1;
    }
    if out.is_empty() {
        vec![base]
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tz::millis_from_civil_utc;

    fn ms(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> i64 {
        millis_from_civil_utc(y, mo, d, h, mi, 0, 0)
    }

    #[test]
    fn build_and_parse_round_trip() {
        let ics = build_ics(&BuildIcsOpts {
            uid: "u1@relay".into(),
            summary: "Lunch with Sam".into(),
            starts_at: ms(2026, 9, 18, 18, 0),
            ends_at: ms(2026, 9, 18, 19, 30),
            location: Some("Main St Café".into()),
            description: Some(
                "Bring the\nreport; don't be late, and bring the very long agenda document too"
                    .into(),
            ),
            attendees: vec![("sam@example.com".into(), None)],
            ..Default::default()
        });
        assert!(ics.contains("BEGIN:VCALENDAR") && ics.contains("END:VCALENDAR"));
        assert!(ics.contains("METHOD:REQUEST"));
        assert!(ics.contains("UID:u1@relay"));
        assert!(ics.contains("DTSTART:20260918T180000Z"));
        assert!(ics.contains("DTEND:20260918T193000Z"));
        assert!(ics.contains("SUMMARY:Lunch with Sam"));
        assert!(ics.contains("LOCATION:Main St Café"));
        assert!(ics.contains("ATTENDEE") && ics.contains("mailto:sam@example.com"));
        assert!(
            !ics.split("\r\n")
                .any(|l| l.encode_utf16().count() > 75 && !l.starts_with(' ')),
            "buildIcs folds long lines"
        );
        let evs = parse_ics(&ics);
        assert_eq!(evs.len(), 1);
        let ev = &evs[0];
        assert_eq!(ev.uid, "u1@relay");
        assert_eq!(ev.summary, "Lunch with Sam");
        assert_eq!(ev.dtstart, "2026-09-18T18:00:00.000Z");
        assert_eq!(ev.dtend, "2026-09-18T19:30:00.000Z");
        assert_eq!(ev.location, "Main St Café");
        assert!(
            ev.description.starts_with("Bring the\nreport; don't be late"),
            "unfolds + unescapes DESCRIPTION: {:?}",
            ev.description
        );

        let two = build_ics(&BuildIcsOpts {
            uid: "a@r".into(),
            summary: "A".into(),
            starts_at: ms(2026, 9, 18, 10, 0),
            ends_at: ms(2026, 9, 18, 11, 0),
            ..Default::default()
        }) + &build_ics(&BuildIcsOpts {
            uid: "b@r".into(),
            summary: "B".into(),
            starts_at: ms(2026, 9, 18, 12, 0),
            ends_at: ms(2026, 9, 18, 13, 0),
            ..Default::default()
        });
        assert_eq!(parse_ics(&two).len(), 2);
    }

    #[test]
    fn parse_ics_date_shapes() {
        assert_eq!(parse_ics_date("", "20260918T140000Z"), "2026-09-18T14:00:00.000Z");
        assert_eq!(parse_ics_date("", "20260918T140000"), "2026-09-18T14:00:00.000Z");
        assert_eq!(parse_ics_date("", "20260918"), "2026-09-18T00:00:00.000Z");
        assert_eq!(parse_ics_date("", "bogus"), "");
        assert_eq!(
            parse_ics_date(";TZID=America/New_York", "20260918T140000"),
            "2026-09-18T18:00:00.000Z"
        );
        // Winter: EST.
        assert_eq!(
            parse_ics_date(";TZID=America/New_York", "20260118T140000"),
            "2026-01-18T19:00:00.000Z"
        );
        // Unknown zone: offset 0, like the Intl catch.
        assert_eq!(
            parse_ics_date(";TZID=Customized Time Zone", "20260918T140000"),
            "2026-09-18T14:00:00.000Z"
        );
    }

    #[test]
    fn parse_ics_defaults_and_garbage() {
        let no_end = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:x@r\r\nDTSTART:20260918T140000Z\r\nSUMMARY:No end\r\nEND:VEVENT\r\nEND:VCALENDAR");
        assert_eq!(no_end.len(), 1);
        assert_eq!(no_end[0].dtend, "2026-09-18T15:00:00.000Z");
        let no_start = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:y@r\r\nSUMMARY:No start\r\nEND:VEVENT\r\nEND:VCALENDAR");
        assert_eq!(no_start.len(), 0);
        assert_eq!(parse_ics("definitely not an ics file").len(), 0);
        assert_eq!(parse_ics("").len(), 0);
        let all_day = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:b@t\r\nDTSTART:20260922\r\nSUMMARY:X\r\nEND:VEVENT\r\nEND:VCALENDAR");
        assert_eq!(all_day.len(), 1);
        assert!(all_day[0].all_day);
        assert_eq!(all_day[0].dtend, "2026-09-23T00:00:00.000Z");
    }

    #[test]
    fn organizer_and_reply_partstat() {
        let with_org = build_ics(&BuildIcsOpts {
            uid: "o@r".into(),
            summary: "Org".into(),
            starts_at: ms(2026, 9, 18, 10, 0),
            ends_at: ms(2026, 9, 18, 11, 0),
            organizer: Some("pal@example.com".into()),
            ..Default::default()
        });
        let parsed = parse_ics(&with_org);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].organizer, "pal@example.com");
        let none = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:n@r\r\nDTSTART:20260918T100000Z\r\nSUMMARY:X\r\nEND:VEVENT\r\nEND:VCALENDAR");
        assert_eq!(none[0].organizer, "");

        let reply = build_ics(&BuildIcsOpts {
            uid: "o@r".into(),
            summary: "Org".into(),
            starts_at: ms(2026, 9, 18, 10, 0),
            ends_at: ms(2026, 9, 18, 11, 0),
            organizer: Some("pal@example.com".into()),
            attendees: vec![("me@example.com".into(), Some("ACCEPTED".into()))],
            method: Some("REPLY".into()),
            ..Default::default()
        });
        assert!(reply.contains("METHOD:REPLY"));
        assert!(reply.contains("ATTENDEE;CN=me@example.com;PARTSTAT=ACCEPTED:mailto:me@example.com"));
        assert_eq!(parse_ics(&reply)[0].method, "REPLY");
    }

    #[test]
    fn attendees_status_rrule_parsing() {
        let evs = parse_ics(
            &[
                "BEGIN:VCALENDAR", "VERSION:2.0",
                "BEGIN:VEVENT", "UID:a@t", "DTSTAMP:20260920T000000Z",
                "DTSTART:20260922T170000Z", "DTEND:20260922T180000Z",
                "SUMMARY:Lunch",
                "ATTENDEE;CN=\"Doe, Jane\":mailto:jane@example.com",
                "ATTENDEE:mailto:plain@example.com",
                "STATUS:CANCELLED",
                "RRULE:FREQ=DAILY;COUNT=3",
                "END:VEVENT", "END:VCALENDAR",
            ]
            .join("\r\n"),
        );
        assert_eq!(evs.len(), 1);
        let ev = &evs[0];
        assert_eq!(ev.attendees.len(), 2);
        assert_eq!(ev.attendees[0].email, "jane@example.com");
        assert_eq!(ev.attendees[0].cn, "Doe, Jane");
        assert_eq!(ev.attendees[1].email, "plain@example.com");
        assert_eq!(ev.attendees[1].cn, "");
        assert_eq!(ev.status, "CANCELLED");
        assert_eq!(ev.rrule, "FREQ=DAILY;COUNT=3");
        assert!(!ev.all_day);
    }

    #[test]
    fn recurrence_expansion() {
        let daily = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY;COUNT=3",
        );
        assert_eq!(daily.len(), 3);
        assert_eq!(daily[0].start, "2026-09-22T17:00:00.000Z");
        assert_eq!(daily[2].start, "2026-09-24T17:00:00.000Z");
        assert_eq!(daily[1].end, "2026-09-23T18:00:00.000Z");

        let weekly = expand_recurrence(
            "2026-09-21T13:00:00.000Z",
            "2026-09-21T13:15:00.000Z",
            "FREQ=WEEKLY;BYDAY=MO,WE;COUNT=4",
        );
        assert_eq!(weekly.len(), 4);
        let days: Vec<&str> = weekly.iter().map(|o| &o.start[..10]).collect();
        assert_eq!(days, ["2026-09-21", "2026-09-23", "2026-09-28", "2026-09-30"]);

        let until = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY;UNTIL=20260924T170000Z",
        );
        assert_eq!(until.len(), 3);

        let interval = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY;INTERVAL=2;COUNT=2",
        );
        assert_eq!(interval.len(), 2);
        assert_eq!(interval[1].start, "2026-09-24T17:00:00.000Z");

        let unbounded = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY",
        );
        assert_eq!(unbounded.len(), 1);

        let capped = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY;COUNT=500",
        );
        assert_eq!(capped.len(), MAX_RRULE_OCCURRENCES);

        let monthly = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=MONTHLY;COUNT=3",
        );
        assert_eq!(monthly.len(), 1);

        let garbage = expand_recurrence(
            "2026-09-22T17:00:00.000Z",
            "2026-09-22T18:00:00.000Z",
            "FREQ=DAILY;COUNT=bogus",
        );
        assert_eq!(garbage.len(), 1);
    }

    #[test]
    fn uid_shape() {
        let u = new_event_uid();
        assert!(u.ends_with("@relay"), "{u}");
        assert!(u.contains('.'), "{u}");
    }
}

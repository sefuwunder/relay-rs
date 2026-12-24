//! Calendar feed (iCal secret-address) sync: fetch a VCALENDAR feed, match
//! its events to contacts, and build import previews — port of
//! `src/calfeed.ts`. Offline except for the single feed fetch the user
//! triggers manually. The feed URL is a secret: it is never logged, and
//! error messages never contain it.
//!
//! The TS uses `fetch`; here the shared hand-rolled client in
//! `fetch.rs` does the wire work, with this module's stricter redirect
//! policy (5 hops, same scheme only) and error strings on top.

use crate::db::{Contact, Db};
use crate::fetch::{fetch_once, parse_url, resolve_url, BodyMode, FetchErrorKind, Request};
use crate::ical::{expand_recurrence, parse_ics, CalEvent};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Feed fetch timeout and response cap.
pub const FEED_TIMEOUT_MS: u64 = 15_000;
pub const FEED_MAX_BYTES: usize = 5 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CalMatch {
    pub contact_id: String,
    pub name: String,
    /// "email" | "name" | "mention"
    pub confidence: String,
    pub conversation_id: String,
    pub conversation_name: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CalRecurring {
    pub index: usize,
    pub total: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CalPreviewEvent {
    /// Dedupe key: uid + "::" + occurrence start. Doubles as the appointment uid.
    pub key: String,
    pub uid: String,
    pub summary: String,
    pub location: String,
    pub description: String,
    pub organizer: String,
    /// ISO UTC.
    pub start: String,
    pub end: String,
    pub all_day: bool,
    pub recurring: Option<CalRecurring>,
    pub cancelled: bool,
    pub already_imported: bool,
    pub matches: Vec<CalMatch>,
    /// Conversation the entry would land in, "" when none.
    pub import_conversation_id: String,
}

/// Stable dedupe key for one event occurrence.
pub fn dedupe_key(uid: &str, start: &str) -> String {
    format!("{uid}::{start}")
}

// ---------- feed fetch ----------

const ERR_REACH: &str = "Couldn't reach the calendar feed — check the URL and your connection.";
const ERR_TIMEOUT: &str = "The calendar feed took too long to respond (15s timeout).";
const ERR_TOO_LARGE: &str = "The calendar feed is too large (over 5 MB).";

/// Fetch an iCal feed URL. Follows up to 5 same-scheme redirects, times out
/// after FEED_TIMEOUT_MS, and refuses bodies over FEED_MAX_BYTES.
/// The URL itself is never logged.
pub fn fetch_ical_feed(url_str: &str) -> Result<String, String> {
    fetch_ical_feed_with_timeout(url_str, FEED_TIMEOUT_MS)
}

fn fetch_ical_feed_with_timeout(url_str: &str, timeout_ms: u64) -> Result<String, String> {
    let first = parse_url(url_str.trim())
        .ok_or_else(|| "That doesn't look like a valid calendar URL.".to_string())?;
    if first.scheme != "http" && first.scheme != "https" {
        return Err("Calendar feed URLs must start with http(s).".to_string());
    }
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let req = Request::get()
        .header("User-Agent", "relay-calendar/1.0")
        .header("Accept", "text/calendar");
    let mut current = first.clone();
    for _hop in 0..6 {
        // Only 2xx bodies are read (the TS reads res.text() only on ok),
        // so an error page's size never trips the feed cap.
        let res = fetch_once(
            &current,
            &req,
            deadline,
            Some(FEED_MAX_BYTES),
            BodyMode::SuccessOnly,
        )
        .map_err(|e| match e.kind {
            FetchErrorKind::Timeout => ERR_TIMEOUT.to_string(),
            FetchErrorKind::TooLarge => ERR_TOO_LARGE.to_string(),
            _ => ERR_REACH.to_string(),
        })?;
        if (300..400).contains(&res.status) {
            let loc = res
                .header("location")
                .ok_or_else(|| "The calendar feed redirected without a destination.".to_string())?;
            let next = resolve_url(&current, &loc).ok_or_else(|| ERR_REACH.to_string())?;
            if next.scheme != first.scheme {
                return Err(
                    "The calendar feed redirected to a different scheme — refusing to follow."
                        .to_string(),
                );
            }
            current = next;
            continue;
        }
        if !(200..300).contains(&res.status) {
            return Err(format!("The calendar feed returned HTTP {}.", res.status));
        }
        return Ok(String::from_utf8_lossy(&res.body).into_owned());
    }
    Err("The calendar feed redirected too many times.".to_string())
}

// ---------- contact matching + preview ----------

fn norm(s: &str) -> String {
    s.to_lowercase()
        .trim()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn conf_rank(conf: &str) -> i32 {
    match conf {
        "email" => 3,
        "name" => 2,
        _ => 1, // mention
    }
}

/// Match an event to the user's contacts. Confidence: an attendee/organizer
/// email matching the contact's email beats an exact name match, which
/// beats a name mentioned in the title/description. One entry per contact
/// (best wins).
pub fn match_contacts(db: &Db, ev: &CalEvent) -> Result<Vec<CalMatch>, String> {
    let contacts = db.list_active_contacts().map_err(|e| e.to_string())?;
    let mut best: HashMap<String, CalMatch> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let consider = |db: &Db,
                        best: &mut HashMap<String, CalMatch>,
                        order: &mut Vec<String>,
                        c: &Contact,
                        conf: &str|
     -> Result<(), String> {
        if let Some(cur) = best.get(&c.id) {
            if conf_rank(conf) <= conf_rank(&cur.confidence) {
                return Ok(());
            }
        }
        let conv = db.find_dm_conversation(&c.id).map_err(|e| e.to_string())?;
        if !best.contains_key(&c.id) {
            order.push(c.id.clone());
        }
        best.insert(
            c.id.clone(),
            CalMatch {
                contact_id: c.id.clone(),
                name: c.name.clone(),
                confidence: conf.to_string(),
                conversation_id: conv.as_ref().map(|v| v.id.clone()).unwrap_or_default(),
                conversation_name: conv
                    .as_ref()
                    .map(|v| {
                        if v.name.is_empty() {
                            c.name.clone()
                        } else {
                            v.name.clone()
                        }
                    })
                    .unwrap_or_default(),
            },
        );
        Ok(())
    };
    let mut emails: HashSet<String> = ev
        .attendees
        .iter()
        .map(|a| norm(&a.email))
        .filter(|e| !e.is_empty())
        .collect();
    if !ev.organizer.is_empty() {
        emails.insert(norm(&ev.organizer));
    }
    let cn_set: HashSet<String> = ev
        .attendees
        .iter()
        .map(|a| norm(&a.cn))
        .filter(|e| !e.is_empty())
        .collect();
    let hay = norm(&format!(
        "{} \u{0} {} \u{0} {}",
        ev.summary, ev.description, ev.location
    ));
    for c in &contacts {
        let cname = norm(&c.name);
        let cemail = norm(&c.email);
        if cname.is_empty() && cemail.is_empty() {
            continue;
        }
        if !cemail.is_empty() && emails.contains(&cemail) {
            consider(db, &mut best, &mut order, c, "email")?;
            continue;
        }
        if cname.chars().count() >= 2 && cn_set.contains(&cname) {
            consider(db, &mut best, &mut order, c, "name")?;
            continue;
        }
        if cname.chars().count() >= 3 && hay.contains(&cname) {
            consider(db, &mut best, &mut order, c, "mention")?;
        }
    }
    let mut out: Vec<CalMatch> = order
        .iter()
        .filter_map(|id| best.remove(id))
        .collect();
    // JS sort is stable; so is sort_by.
    out.sort_by(|a, b| conf_rank(&b.confidence).cmp(&conf_rank(&a.confidence)));
    Ok(out)
}

/// Expand events (recurrences become one preview row each) with match info.
pub fn preview_from_events(
    db: &Db,
    events: &[CalEvent],
) -> Result<Vec<CalPreviewEvent>, String> {
    let mut out = Vec::new();
    for ev in events {
        let occs = expand_recurrence(&ev.dtstart, &ev.dtend, &ev.rrule);
        let matches = match_contacts(db, ev)?;
        let cancelled = ev.status == "CANCELLED";
        let total = occs.len();
        let base_uid = if ev.uid.is_empty() {
            format!("{}|{}", ev.summary, ev.dtstart)
        } else {
            ev.uid.clone()
        };
        for (i, o) in occs.iter().enumerate() {
            let key = dedupe_key(&base_uid, &o.start);
            let target = matches
                .first()
                .map(|m| m.conversation_id.clone())
                .unwrap_or_default();
            let already_imported = db
                .get_appointment_by_uid(&key)
                .map_err(|e| e.to_string())?
                .is_some();
            out.push(CalPreviewEvent {
                key,
                uid: ev.uid.clone(),
                summary: ev.summary.clone(),
                location: ev.location.clone(),
                description: ev.description.clone(),
                organizer: ev.organizer.clone(),
                start: o.start.clone(),
                end: o.end.clone(),
                all_day: ev.all_day,
                recurring: if total > 1 {
                    Some(CalRecurring { index: i + 1, total })
                } else {
                    None
                },
                cancelled,
                already_imported,
                matches: matches.clone(),
                import_conversation_id: target,
            });
        }
    }
    Ok(out)
}

/// Parse feed text into preview rows; friendly error when empty.
pub fn preview_from_feed_text(db: &Db, text: &str) -> Result<Vec<CalPreviewEvent>, String> {
    let events = parse_ics(text);
    if events.is_empty() {
        return Err("No calendar events found in this feed.".to_string());
    }
    preview_from_events(db, &events)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NewContact;
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    fn contact(db: &Db, name: &str, email: &str) -> Contact {
        db.create_contact(NewContact {
            name: name.to_string(),
            email: email.to_string(),
            color: "#0a84ff".to_string(),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn matching_and_preview() {
        let db = Db::open_in_memory().unwrap();
        let pal = contact(&db, "Cal Pal", "pal@example.com");
        let _loner = contact(&db, "Lonely Lou", "lou@example.com");
        // Created directly — no dm_for, so no conversation exists.

        let evs = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:m@t\r\nDTSTART:20260922T170000Z\r\nDTEND:20260922T180000Z\r\nSUMMARY:Lunch\r\nATTENDEE;CN=Cal Pal:mailto:pal@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR");
        let ms = match_contacts(&db, &evs[0]).unwrap();
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].contact_id, pal.id);
        assert_eq!(ms[0].confidence, "email");
        assert_eq!(ms[0].conversation_id, "");

        let mention = parse_ics("BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:n@t\r\nDTSTART:20260922T170000Z\r\nSUMMARY:Dinner with Lonely Lou\r\nEND:VEVENT\r\nEND:VCALENDAR");
        let ms2 = match_contacts(&db, &mention[0]).unwrap();
        assert_eq!(ms2.len(), 1);
        assert_eq!(ms2[0].confidence, "mention");

        let prev = preview_from_feed_text(&db, "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:m@t\r\nDTSTART:20260922T170000Z\r\nDTEND:20260922T180000Z\r\nSUMMARY:Lunch\r\nATTENDEE:mailto:pal@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR").unwrap();
        assert_eq!(prev.len(), 1);
        assert_eq!(prev[0].key, "m@t::2026-09-22T17:00:00.000Z");
        assert_eq!(prev[0].import_conversation_id, "");
        assert!(!prev[0].already_imported);
        assert_eq!(prev[0].recurring, None);

        let err = preview_from_feed_text(&db, "definitely not a calendar").unwrap_err();
        assert!(err.to_lowercase().contains("no calendar events"), "{err}");

        // Recurring + cancelled preview rows.
        let prev = preview_from_feed_text(&db, "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:r@t\r\nDTSTART:20260922T170000Z\r\nDTEND:20260922T180000Z\r\nSUMMARY:Standup\r\nRRULE:FREQ=DAILY;COUNT=2\r\nSTATUS:CANCELLED\r\nEND:VEVENT\r\nEND:VCALENDAR").unwrap();
        assert_eq!(prev.len(), 2);
        assert_eq!(prev[0].recurring, Some(CalRecurring { index: 1, total: 2 }));
        assert_eq!(prev[1].recurring, Some(CalRecurring { index: 2, total: 2 }));
        assert!(prev[0].cancelled);
    }

    /// Stub feed server: routes by path, one request per connection.
    fn stub_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request_line = String::new();
                    let _ = reader.read_line(&mut request_line);
                    // Drain headers.
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) if line.trim().is_empty() => break,
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    let path = request_line.split_whitespace().nth(1).unwrap_or("/");
                    let feed = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:m@t\r\nDTSTART:20260922T170000Z\r\nSUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR";
                    let response: Vec<u8> = match path {
                        "/feed.ics" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/calendar\r\nContent-Length: {}\r\n\r\n{feed}",
                            feed.len()
                        )
                        .into_bytes(),
                        "/chunked" => format!(
                            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{feed}\r\n0\r\n\r\n",
                            feed.len()
                        )
                        .into_bytes(),
                        "/redir" => {
                            "HTTP/1.1 302 Found\r\nLocation: /feed.ics\r\nContent-Length: 0\r\n\r\n"
                                .to_string()
                                .into_bytes()
                        }
                        "/redir-evil" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: https://127.0.0.1:{port}/feed.ics\r\nContent-Length: 0\r\n\r\n"
                        )
                        .into_bytes(),
                        "/redir-loop" => {
                            "HTTP/1.1 302 Found\r\nLocation: /redir-loop\r\nContent-Length: 0\r\n\r\n"
                                .to_string()
                                .into_bytes()
                        }
                        "/big" => {
                            let big = "x".repeat(FEED_MAX_BYTES + 1);
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{big}",
                                big.len()
                            )
                            .into_bytes()
                        }
                        "/slow" => {
                            std::thread::sleep(Duration::from_millis(2000));
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{feed}",
                                feed.len()
                            )
                            .into_bytes()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
                            .to_string()
                            .into_bytes(),
                    };
                    let _ = stream.write_all(&response);
                });
            }
        });
        port
    }

    #[test]
    fn feed_fetch_modes() {
        let port = stub_server();
        let ok = fetch_ical_feed(&format!("http://127.0.0.1:{port}/feed.ics")).unwrap();
        assert!(ok.contains("BEGIN:VCALENDAR"));
        let chunked = fetch_ical_feed(&format!("http://127.0.0.1:{port}/chunked")).unwrap();
        assert!(chunked.contains("SUMMARY:Lunch"));
        // Same-scheme redirect followed.
        assert!(fetch_ical_feed(&format!("http://127.0.0.1:{port}/redir")).is_ok());
        // Cross-scheme redirect refused.
        let err = fetch_ical_feed(&format!("http://127.0.0.1:{port}/redir-evil")).unwrap_err();
        assert!(err.contains("scheme"), "{err}");
        // Redirect loop.
        let err = fetch_ical_feed(&format!("http://127.0.0.1:{port}/redir-loop")).unwrap_err();
        assert!(err.contains("too many"), "{err}");
        // Oversize.
        let err = fetch_ical_feed(&format!("http://127.0.0.1:{port}/big")).unwrap_err();
        assert!(err.contains("too large"), "{err}");
        // HTTP error status.
        let err = fetch_ical_feed(&format!("http://127.0.0.1:{port}/nope")).unwrap_err();
        assert!(err.contains("HTTP 404"), "{err}");
        // Slow feed hits the timeout (shortened seam; message is the 15s one).
        let err =
            fetch_ical_feed_with_timeout(&format!("http://127.0.0.1:{port}/slow"), 300).unwrap_err();
        assert!(err.contains("too long"), "{err}");
        // Non-http(s) and garbage URLs.
        let err = fetch_ical_feed("ftp://example.com/cal.ics").unwrap_err();
        assert!(err.contains("http(s)"), "{err}");
        let err = fetch_ical_feed("not a url").unwrap_err();
        assert!(err.contains("valid calendar URL"), "{err}");
        // Unreachable.
        let err = fetch_ical_feed("http://127.0.0.1:1/feed.ics").unwrap_err();
        assert!(err.contains("Couldn't reach"), "{err}");
    }

}

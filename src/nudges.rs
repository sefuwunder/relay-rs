//! Conversation nudges: gentle, server-computed reminders that keep cadence
//! flowing — unanswered threads, quiet threads, and Greenroom follow-ups.
//! Port of `src/nudges.ts`. Follows the commitments-nudge pattern: computed
//! on request (no timers), surfaced via GET /api/nudges on the client's
//! 15s poll.

use crate::db::{is_staged_member_id, now_millis, Contact, Db};
use crate::tz::parse_iso_millis;
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Nudge {
    /// "unanswered:<conv>" | "stale:<conv>" | "followup:<stagedId>"
    pub key: String,
    /// "unanswered" | "stale" | "staged_followup"
    #[serde(rename = "type")]
    pub kind: String,
    /// "" for staged_followup.
    pub conversation_id: String,
    /// "" unless staged_followup.
    pub staged_id: String,
    pub title: String,
    pub body: String,
    pub days: i64,
}

const DAY: i64 = 86_400_000;

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct NudgeRow {
    pub key: String,
    pub snoozed_until: i64,
    pub dismissed_until: i64,
    pub last_fired_at: i64,
}

type NResult<T> = crate::db::Result<T>;

fn err<T>(msg: impl Into<String>) -> NResult<T> {
    Err(crate::db::DbError(msg.into()))
}

fn map_err<T>(r: NResult<T>) -> Result<T, String> {
    r.map_err(|e| e.0)
}

fn nudge_row_from_row(row: &Row) -> rusqlite::Result<NudgeRow> {
    Ok(NudgeRow {
        key: row.get(0)?,
        snoozed_until: row.get(1)?,
        dismissed_until: row.get(2)?,
        last_fired_at: row.get(3)?,
    })
}

fn get_state(conn: &Connection, key: &str) -> NResult<Option<NudgeRow>> {
    Ok(conn
        .query_row(
            "SELECT key, snoozed_until, dismissed_until, last_fired_at FROM nudge_state WHERE key = ?",
            params![key],
            nudge_row_from_row,
        )
        .optional()?)
}

/// Stamp last_fired_at when a nudge is returned (idempotent per trigger window).
fn stamp_fired(conn: &Connection, key: &str, now: i64) -> NResult<()> {
    conn.execute(
        "INSERT INTO nudge_state (key, snoozed_until, dismissed_until, last_fired_at) \
         VALUES (?, 0, 0, ?) ON CONFLICT(key) DO UPDATE SET last_fired_at = ?",
        params![key, now, now],
    )?;
    Ok(())
}

fn suppressed(row: &Option<NudgeRow>, now: i64) -> bool {
    match row {
        None => false,
        Some(r) => r.snoozed_until > now || r.dismissed_until > now,
    }
}

fn member_ids(conn: &Connection, conversation_id: &str) -> NResult<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT contact_id FROM members WHERE conversation_id = ?")?;
    let rows = stmt.query_map(params![conversation_id], |row| row.get::<_, String>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

/// Contact ids on a thread that are staged members ("staged:<id>").
fn staged_member_ids(conn: &Connection, conversation_id: &str) -> NResult<Vec<String>> {
    Ok(member_ids(conn, conversation_id)?
        .into_iter()
        .filter(|id| is_staged_member_id(id))
        .collect())
}

/// Latest inbound message time in a thread (0 when none).
fn latest_inbound_at(conn: &Connection, conversation_id: &str) -> NResult<i64> {
    let m: Option<String> = conn.query_row(
        "SELECT MAX(created_at) AS m FROM messages WHERE conversation_id = ? AND direction = 'in'",
        params![conversation_id],
        |row| row.get(0),
    )?;
    Ok(m.as_deref().and_then(parse_iso_millis).unwrap_or(0))
}

/// The single real contact on a 1:1 thread (null for groups / staged threads).
fn dm_contact(conn: &Connection, conversation_id: &str) -> NResult<Option<Contact>> {
    let real: Vec<String> = member_ids(conn, conversation_id)?
        .into_iter()
        .filter(|id| !is_staged_member_id(id))
        .collect();
    if real.len() != 1 {
        return Ok(None);
    }
    // Same column list as db.rs CONTACT_COLS.
    Ok(conn
        .query_row(
            "SELECT id, name, email, gv_number, matrix_id, matrix_room_id, color, notes, \
             photo, kind, agent_url, agent_secret, archived, cadence_days, created_at \
             FROM contacts WHERE id = ?",
            params![real[0]],
            |row| {
                Ok(Contact {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    email: row.get(2)?,
                    gv_number: row.get(3)?,
                    matrix_id: row.get(4)?,
                    matrix_room_id: row.get(5)?,
                    color: row.get(6)?,
                    notes: row.get(7)?,
                    photo: row.get(8)?,
                    kind: row.get(9)?,
                    agent_url: row.get(10)?,
                    agent_secret: row.get(11)?,
                    archived: row.get(12)?,
                    cadence_days: Some(row.get(13)?),
                    created_at: row.get(14)?,
                })
            },
        )
        .optional()?)
}

/// Conversation id of a staged contact's 1:1 thread ("" when none yet).
fn staged_thread_id(conn: &Connection, staged_id: &str) -> NResult<String> {
    let r: Option<String> = conn
        .query_row(
            "SELECT conversation_id FROM members WHERE contact_id = ? LIMIT 1",
            params![format!("staged:{staged_id}")],
            |row| row.get(0),
        )
        .optional()?;
    Ok(r.unwrap_or_default())
}

fn has_outbound(conn: &Connection, conversation_id: &str) -> NResult<bool> {
    if conversation_id.is_empty() {
        return Ok(false);
    }
    let r: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM messages WHERE conversation_id = ? AND direction = 'out' LIMIT 1",
            params![conversation_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(r.is_some())
}

fn cadence_label_for(v: i64) -> Option<&'static str> {
    match v {
        3 => Some("every 3 days"),
        14 => Some("every 2 weeks"),
        30 => Some("monthly"),
        _ => None,
    }
}

/// What the client's nudge check should surface right now.
pub fn list_nudges(db: &Db) -> Result<Vec<Nudge>, String> {
    let now = now_millis();
    // Fetched before taking the connection lock (each Db method locks).
    let conversations = map_err(db.list_conversations(false))?;
    let staged = map_err(db.list_staged_contacts())?;
    map_err(db.with_conn(|conn| {
        let mut out: Vec<Nudge> = Vec::new();
        // Threads where the unanswered nudge fired this pass: the stale nudge
        // stays quiet for them — one nudge per thread per pass, no piling up.
        let mut unanswered_fired: HashSet<String> = HashSet::new();

        for c in &conversations {
            let last_at_raw = match &c.last_at {
                Some(s) if !s.is_empty() => s,
                _ => continue,
            };
            // Staged threads are covered by staged_followup only — never double-nudge.
            if !staged_member_ids(conn, &c.conversation.id)?.is_empty() {
                continue;
            }
            let last_at = match parse_iso_millis(last_at_raw) {
                Some(t) => t,
                None => continue,
            };
            let days_silent = (now - last_at).div_euclid(DAY);
            let is_group = c.conversation.is_group != 0;
            // AI agents aren't people you owe replies to — no cadence nudges on 1:1s.
            let dm = if is_group {
                None
            } else {
                dm_contact(conn, &c.conversation.id)?
            };
            if !is_group && dm.as_ref().map(|d| d.kind == "agent").unwrap_or(true) {
                continue;
            }

            // ---- unanswered: I sent the last message, 3+ days, no reply ----
            if c.last_direction.as_deref() == Some("out") && now - last_at >= 3 * DAY {
                let key = format!("unanswered:{}", c.conversation.id);
                let row = get_state(conn, &key)?;
                let latest_inbound = latest_inbound_at(conn, &c.conversation.id)?;
                let fresh_streak = row
                    .as_ref()
                    .map(|r| r.last_fired_at == 0 || r.last_fired_at < latest_inbound)
                    .unwrap_or(true);
                if !suppressed(&row, now) && fresh_streak {
                    let name = if is_group {
                        if c.conversation.name.is_empty() {
                            "the group".to_string()
                        } else {
                            c.conversation.name.clone()
                        }
                    } else {
                        dm.as_ref()
                            .map(|d| d.name.clone())
                            .unwrap_or_else(|| "them".to_string())
                    };
                    out.push(Nudge {
                        key: key.clone(),
                        kind: "unanswered".to_string(),
                        conversation_id: c.conversation.id.clone(),
                        staged_id: String::new(),
                        title: format!("Still waiting on {name}?"),
                        body: format!("{name} hasn't replied in {days_silent} days."),
                        days: days_silent,
                    });
                    stamp_fired(conn, &key, now)?;
                    unanswered_fired.insert(c.conversation.id.clone());
                }
            }

            // ---- stale: nothing at all for the contact's cadence (groups: 7d) ----
            let (cadence, name): (Option<i64>, String) = if is_group {
                (
                    Some(7),
                    if c.conversation.name.is_empty() {
                        "the group".to_string()
                    } else {
                        c.conversation.name.clone()
                    },
                )
            } else {
                let contact = match &dm {
                    Some(d) => d,
                    None => continue,
                };
                let cadence = match contact.cadence() {
                    None | Some(0) => None,
                    Some(v) => Some(v),
                };
                (cadence, contact.name.clone())
            };
            if let Some(cadence) = cadence {
                if cadence != 0
                    && days_silent >= cadence
                    && !unanswered_fired.contains(&c.conversation.id)
                {
                    let key = format!("stale:{}", c.conversation.id);
                    let row = get_state(conn, &key)?;
                    // Refire after another full cadence window of continued silence.
                    let due = row
                        .as_ref()
                        .map(|r| {
                            r.last_fired_at == 0
                                || now - r.last_fired_at >= cadence * DAY
                        })
                        .unwrap_or(true);
                    if !suppressed(&row, now) && due {
                        out.push(Nudge {
                            key: key.clone(),
                            kind: "stale".to_string(),
                            conversation_id: c.conversation.id.clone(),
                            staged_id: String::new(),
                            title: format!("Quiet with {name} lately."),
                            body: format!(
                                "It's been {days_silent} days since you talked to {name}."
                            ),
                            days: days_silent,
                        });
                        stamp_fired(conn, &key, now)?;
                    }
                }
            }
        }

        // ---- staged_followup: Greenroom contact, no outbound yet, staged 2+ days ago ----
        for s in &staged {
            if s.status != "staged" {
                continue;
            }
            let thread_id = staged_thread_id(conn, &s.id)?;
            if has_outbound(conn, &thread_id)? {
                continue;
            }
            let age_days = (now - s.created_at).div_euclid(DAY);
            if age_days < 2 {
                continue;
            }
            // Math.ceil((expires_at - now) / DAY), exact for negatives too.
            let days_left = -((now - s.expires_at).div_euclid(DAY));
            let key = format!("followup:{}", s.id);
            let row = get_state(conn, &key)?;
            // Refire once as expiry approaches (3 days out), if still no outbound.
            let due = row
                .as_ref()
                .map(|r| {
                    r.last_fired_at == 0
                        || (days_left <= 3 && now - r.last_fired_at >= 3 * DAY)
                })
                .unwrap_or(true);
            if !suppressed(&row, now) && due {
                out.push(Nudge {
                    key: key.clone(),
                    kind: "staged_followup".to_string(),
                    conversation_id: thread_id,
                    staged_id: s.id.clone(),
                    title: format!("Follow up with {}?", s.name),
                    body: format!("You haven't followed up with {} yet.", s.name),
                    days: age_days,
                });
                stamp_fired(conn, &key, now)?;
            }
        }

        Ok(out)
    }))
}

/// Snooze a nudge for N days (1–30). A lapsed snooze refires — snoozing
/// means "remind me in N days", so the refire clock restarts from the lapse.
pub fn snooze_nudge(db: &Db, key: &str, days: f64) -> Result<NudgeRow, String> {
    if !days.is_finite() || days < 1.0 || days > 30.0 {
        return Err("Snooze 1\u{2013}30 days.".to_string());
    }
    map_err(db.with_conn(|conn| {
        assert_nudge_target(conn, key)?;
        // Math.round(n * DAY) — half toward +infinity; n is positive here.
        let until = now_millis() + (days * DAY as f64 + 0.5).floor() as i64;
        conn.execute(
            "INSERT INTO nudge_state (key, snoozed_until, dismissed_until, last_fired_at) \
             VALUES (?, ?, 0, 0) ON CONFLICT(key) DO UPDATE SET snoozed_until = ?, last_fired_at = 0",
            params![key, until, until],
        )?;
        Ok(get_state(conn, key)?.expect("just upserted"))
    }))
}

/// Dismiss a nudge until its *next* natural trigger — never forever:
/// - stale → next cadence window
/// - unanswered → next unanswered streak (marks this streak handled)
/// - staged_followup → expiry (the follow-up window is over then anyway)
pub fn dismiss_nudge(db: &Db, key: &str) -> Result<NudgeRow, String> {
    map_err(db.with_conn(|conn| {
        let now = now_millis();
        let (kind, id) = split_key(key)?;
        if kind == "stale" {
            let cadence = match cadence_for_conversation(conn, id)? {
                Some(c) if c != 0 => c,
                _ => return err("not found"),
            };
            let until = now + cadence * DAY;
            conn.execute(
                "INSERT INTO nudge_state (key, snoozed_until, dismissed_until, last_fired_at) \
                 VALUES (?, 0, ?, 0) ON CONFLICT(key) DO UPDATE SET dismissed_until = ?",
                params![key, until, until],
            )?;
        } else if kind == "unanswered" {
            if !conversation_exists(conn, id)? {
                return err("not found");
            }
            // Mark this streak handled: the next streak (a reply, then another
            // unanswered 3-day wait) fires fresh because latestInboundAt advances.
            conn.execute(
                "INSERT INTO nudge_state (key, snoozed_until, dismissed_until, last_fired_at) \
                 VALUES (?, 0, 0, ?) ON CONFLICT(key) DO UPDATE SET last_fired_at = ?",
                params![key, now, now],
            )?;
        } else if kind == "followup" {
            let expires_at = match staged_expires_at(conn, id)? {
                Some(e) => e,
                None => return err("not found"),
            };
            let until = expires_at.max(now + DAY);
            conn.execute(
                "INSERT INTO nudge_state (key, snoozed_until, dismissed_until, last_fired_at) \
                 VALUES (?, 0, ?, 0) ON CONFLICT(key) DO UPDATE SET dismissed_until = ?",
                params![key, until, until],
            )?;
        } else {
            return err("not found");
        }
        Ok(get_state(conn, key)?.expect("just upserted"))
    }))
}

fn split_key(key: &str) -> NResult<(&str, &str)> {
    let i = match key.find(':') {
        Some(i) => i,
        None => return err("not found"),
    };
    let (kind, id) = (&key[..i], &key[i + 1..]);
    if !matches!(kind, "unanswered" | "stale" | "followup") || id.is_empty() {
        return err("not found");
    }
    Ok((kind, id))
}

fn conversation_exists(conn: &Connection, id: &str) -> NResult<bool> {
    let r: Option<String> = conn
        .query_row(
            "SELECT id FROM conversations WHERE id = ?",
            params![id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(r.is_some())
}

fn staged_expires_at(conn: &Connection, id: &str) -> NResult<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT expires_at FROM staged_contacts WHERE id = ?",
            params![id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Throw unless the key names a real nudge target.
fn assert_nudge_target(conn: &Connection, key: &str) -> NResult<()> {
    let (kind, id) = split_key(key)?;
    if kind == "followup" {
        if staged_expires_at(conn, id)?.is_none() {
            return err("not found");
        }
    } else if !conversation_exists(conn, id)? {
        return err("not found");
    }
    Ok(())
}

/// Cadence in days for a conversation (groups: 7; 1:1: the contact's setting).
fn cadence_for_conversation(
    conn: &Connection,
    conversation_id: &str,
) -> NResult<Option<i64>> {
    let is_group: Option<i64> = conn
        .query_row(
            "SELECT is_group FROM conversations WHERE id = ?",
            params![conversation_id],
            |row| row.get(0),
        )
        .optional()?;
    let is_group = match is_group {
        Some(g) => g,
        None => return Ok(None),
    };
    if is_group != 0 {
        return Ok(Some(7));
    }
    let contact = match dm_contact(conn, conversation_id)? {
        Some(c) => c,
        None => return Ok(None),
    };
    if contact.kind == "agent" {
        return Ok(None);
    }
    Ok(match contact.cadence() {
        None | Some(0) => None,
        Some(v) => Some(v),
    })
}

/// Human label for the cadence picker.
pub fn cadence_label(v: Option<i64>) -> &'static str {
    match v {
        None | Some(0) => "Never",
        Some(v) => cadence_label_for(v).unwrap_or("Weekly"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{iso_from_millis, uid};
    use rusqlite::params_from_iter;

    fn iso_ago(ms: i64) -> String {
        iso_from_millis(now_millis() - ms)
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

    fn mk_contact(db: &Db, name: &str, kind: &str, cadence: Option<i64>) -> String {
        let id = uid();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO contacts (id, name, email, gv_number, matrix_id, matrix_room_id, color, notes, photo, kind, agent_url, agent_secret, archived, cadence_days, created_at) \
                 VALUES (?, ?, '', '', '', '', '', '', '', ?, '', '', 0, ?, ?)",
                params![id, name, kind, cadence, crate::db::now_iso()],
            )?;
            Ok(())
        })
        .unwrap();
        id
    }

    fn mk_conv(db: &Db, members: &[&str], is_group: bool, name: &str) -> String {
        let id = uid();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO conversations (id, name, is_group, matrix_room_id, last_read_at, archived, created_at) VALUES (?, ?, ?, '', '', 0, ?)",
                params![id, name, if is_group { 1 } else { 0 }, crate::db::now_iso()],
            )?;
            for m in members {
                conn.execute(
                    "INSERT INTO members (conversation_id, contact_id) VALUES (?, ?)",
                    params![id, m],
                )?;
            }
            Ok(())
        })
        .unwrap();
        id
    }

    fn mk_msg(db: &Db, conv: &str, direction: &str, age_ms: i64) {
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO messages (id, conversation_id, channel, direction, body, subject, external_id, message_id, participants, status, created_at) \
                 VALUES (?, ?, 'email', ?, 'hello', '', '', '', '', '', ?)",
                params![uid(), conv, direction, iso_ago(age_ms)],
            )?;
            Ok(())
        })
        .unwrap();
    }

    fn mk_staged(db: &Db, name: &str, age_ms: i64) -> String {
        let id = uid();
        let t = now_millis() - age_ms;
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO staged_contacts (id, name, channel, handle, met_at, met_where, met_about, notes, expires_at, extended, status, replied, created_at) \
                 VALUES (?, ?, 'email', ?, ?, 'Conf', 'things', '', ?, 0, 'staged', 0, ?)",
                params![
                    id,
                    name,
                    format!("{}@x.com", name.replace(' ', "").to_lowercase()),
                    t,
                    t + age_ms + 14 * DAY,
                    t
                ],
            )?;
            Ok(())
        })
        .unwrap();
        id
    }

    fn staged_thread(db: &Db, staged_id: &str) -> String {
        let id = uid();
        db.with_conn(|conn| {
            conn.execute(
                "INSERT INTO conversations (id, name, is_group, matrix_room_id, last_read_at, archived, created_at) VALUES (?, '', 0, '', '', 0, ?)",
                params![id, crate::db::now_iso()],
            )?;
            conn.execute(
                "INSERT INTO members (conversation_id, contact_id) VALUES (?, ?)",
                params![id, format!("staged:{staged_id}")],
            )?;
            Ok(())
        })
        .unwrap();
        id
    }

    fn keys(db: &Db, kind: &str) -> Vec<String> {
        list_nudges(db)
            .unwrap()
            .into_iter()
            .filter(|n| kind.is_empty() || n.kind == kind)
            .map(|n| n.key)
            .collect()
    }

    fn set_state(db: &Db, sql: &str, key: &str, val: i64) {
        db.with_conn(|conn| {
            conn.execute(sql, params![val, key])?;
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn unanswered_fires_at_3d_not_2d_and_resets_on_reply() {
        let db = fresh();
        let c = mk_contact(&db, "Ava", "person", Some(7));
        let conv = mk_conv(&db, &[&c], false, "");
        mk_msg(&db, &conv, "out", 2 * DAY + 3_600_000);
        assert!(!keys(&db, "unanswered").contains(&format!("unanswered:{conv}")));
        exec(
            &db,
            "UPDATE messages SET created_at = ? WHERE conversation_id = ?",
            &[&iso_ago(3 * DAY + 3_600_000), &conv],
        );
        let ns: Vec<Nudge> = list_nudges(&db)
            .unwrap()
            .into_iter()
            .filter(|n| n.key == format!("unanswered:{conv}"))
            .collect();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].days, 3);
        assert!(ns[0].title.contains("Ava") && ns[0].body.contains("hasn't replied"));
        // No refire without a new exchange.
        assert!(!keys(&db, "unanswered").contains(&format!("unanswered:{conv}")));
        // A reply resets the streak: first fire 8d ago, reply + outbound 6d ago.
        set_state(
            &db,
            "UPDATE nudge_state SET last_fired_at = ? WHERE key = ?",
            &format!("unanswered:{conv}"),
            now_millis() - 8 * DAY,
        );
        mk_msg(&db, &conv, "in", 6 * DAY);
        mk_msg(&db, &conv, "out", 6 * DAY - 3_600_000);
        assert!(keys(&db, "unanswered").contains(&format!("unanswered:{conv}")));
    }

    #[test]
    fn unanswered_silent_when_they_wrote_last() {
        let db = fresh();
        let c = mk_contact(&db, "Ben", "person", Some(7));
        let conv = mk_conv(&db, &[&c], false, "");
        mk_msg(&db, &conv, "in", 4 * DAY);
        assert!(!keys(&db, "unanswered").contains(&format!("unanswered:{conv}")));
    }

    #[test]
    fn stale_cadences_groups_agents() {
        let db = fresh();
        // Default cadence 7 fires at 8d.
        let eli = mk_contact(&db, "Eli", "person", Some(7));
        let conv = mk_conv(&db, &[&eli], false, "");
        mk_msg(&db, &conv, "in", 8 * DAY);
        let ns: Vec<Nudge> = list_nudges(&db)
            .unwrap()
            .into_iter()
            .filter(|n| n.key == format!("stale:{conv}"))
            .collect();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].days, 8);
        assert!(ns[0].title.contains("Quiet with Eli"));
        // Refires after another full window.
        assert!(!keys(&db, "stale").contains(&format!("stale:{conv}")));
        set_state(
            &db,
            "UPDATE nudge_state SET last_fired_at = ? WHERE key = ?",
            &format!("stale:{conv}"),
            now_millis() - 8 * DAY,
        );
        exec(
            &db,
            "UPDATE messages SET created_at = ? WHERE conversation_id = ?",
            &[&iso_ago(16 * DAY), &conv],
        );
        assert!(keys(&db, "stale").contains(&format!("stale:{conv}")));
        // Custom cadence 14.
        let fay = mk_contact(&db, "Fay", "person", Some(14));
        let conv2 = mk_conv(&db, &[&fay], false, "");
        mk_msg(&db, &conv2, "in", 10 * DAY);
        assert!(!keys(&db, "stale").contains(&format!("stale:{conv2}")));
        exec(
            &db,
            "UPDATE messages SET created_at = ? WHERE conversation_id = ?",
            &[&iso_ago(15 * DAY), &conv2],
        );
        assert!(keys(&db, "stale").contains(&format!("stale:{conv2}")));
        // Never (null).
        let gus = mk_contact(&db, "Gus", "person", None);
        let conv3 = mk_conv(&db, &[&gus], false, "");
        mk_msg(&db, &conv3, "in", 30 * DAY);
        assert!(!keys(&db, "stale").contains(&format!("stale:{conv3}")));
        // Group fixed 7d, names the group.
        let ivy = mk_contact(&db, "Ivy", "person", Some(7));
        let jay = mk_contact(&db, "Jay", "person", Some(7));
        let grp = mk_conv(&db, &[&ivy, &jay], true, "Weekend crew");
        mk_msg(&db, &grp, "in", 8 * DAY);
        let ns: Vec<Nudge> = list_nudges(&db)
            .unwrap()
            .into_iter()
            .filter(|n| n.key == format!("stale:{grp}"))
            .collect();
        assert_eq!(ns.len(), 1);
        assert!(ns[0].title.contains("Weekend crew"));
        // Agent 1:1 excluded entirely.
        let milton = mk_contact(&db, "Milton", "agent", Some(7));
        let aconv = mk_conv(&db, &[&milton], false, "");
        mk_msg(&db, &aconv, "out", 10 * DAY);
        let ks = keys(&db, "");
        assert!(!ks.contains(&format!("unanswered:{aconv}")));
        assert!(!ks.contains(&format!("stale:{aconv}")));
    }

    #[test]
    fn unanswered_and_stale_do_not_double_nudge() {
        let db = fresh();
        let c = mk_contact(&db, "Quinn", "person", Some(7));
        let conv = mk_conv(&db, &[&c], false, "");
        mk_msg(&db, &conv, "out", 10 * DAY);
        let ks = keys(&db, "");
        assert!(ks.contains(&format!("unanswered:{conv}")));
        assert!(!ks.contains(&format!("stale:{conv}")));
    }

    #[test]
    fn staged_followup_lifecycle() {
        let db = fresh();
        let s = mk_staged(&db, "Kim", 3 * DAY);
        let ns: Vec<Nudge> = list_nudges(&db)
            .unwrap()
            .into_iter()
            .filter(|n| n.key == format!("followup:{s}"))
            .collect();
        assert_eq!(ns.len(), 1);
        assert_eq!(ns[0].kind, "staged_followup");
        assert!(ns[0].body.contains("Kim"));
        assert!(!keys(&db, "staged_followup").contains(&format!("followup:{s}")));
        // 12 days staged, 2 days left, last fire 4d ago -> refire window.
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE staged_contacts SET created_at = ?, expires_at = ? WHERE id = ?",
                params![now_millis() - 12 * DAY, now_millis() + 2 * DAY, s],
            )?;
            Ok(())
        })
        .unwrap();
        set_state(
            &db,
            "UPDATE nudge_state SET last_fired_at = ? WHERE key = ?",
            &format!("followup:{s}"),
            now_millis() - 4 * DAY,
        );
        assert!(keys(&db, "staged_followup").contains(&format!("followup:{s}")));
        // Silent once you've messaged them.
        let lee = mk_staged(&db, "Lee", 3 * DAY);
        let t = staged_thread(&db, &lee);
        mk_msg(&db, &t, "out", DAY);
        assert!(!keys(&db, "staged_followup").contains(&format!("followup:{lee}")));
    }

    #[test]
    fn snooze_and_dismiss() {
        let db = fresh();
        // Snooze suppresses, then refires after the lapse.
        let nia = mk_contact(&db, "Nia", "person", Some(7));
        let conv = mk_conv(&db, &[&nia], false, "");
        mk_msg(&db, &conv, "in", 9 * DAY);
        let k = format!("stale:{conv}");
        assert!(keys(&db, "stale").contains(&k));
        let st = snooze_nudge(&db, &k, 3.0).unwrap();
        assert!(st.snoozed_until > now_millis() + 2 * DAY);
        assert!(!keys(&db, "stale").contains(&k));
        set_state(
            &db,
            "UPDATE nudge_state SET snoozed_until = ? WHERE key = ?",
            &k,
            now_millis() - 1000,
        );
        assert!(keys(&db, "stale").contains(&k));
        // Dismiss stale suppresses until the next window.
        let ola = mk_contact(&db, "Ola", "person", Some(7));
        let conv2 = mk_conv(&db, &[&ola], false, "");
        mk_msg(&db, &conv2, "in", 9 * DAY);
        let k2 = format!("stale:{conv2}");
        assert!(keys(&db, "stale").contains(&k2));
        let st = dismiss_nudge(&db, &k2).unwrap();
        assert!(st.dismissed_until > now_millis() + 6 * DAY);
        assert!(!keys(&db, "stale").contains(&k2));
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE nudge_state SET dismissed_until = 0, last_fired_at = ? WHERE key = ?",
                params![now_millis() - 8 * DAY, k2],
            )?;
            Ok(())
        })
        .unwrap();
        assert!(keys(&db, "stale").contains(&k2));
        // Dismiss unanswered suppresses the streak; a new streak fires.
        let pam = mk_contact(&db, "Pam", "person", Some(7));
        let conv3 = mk_conv(&db, &[&pam], false, "");
        mk_msg(&db, &conv3, "out", 18 * DAY);
        let k3 = format!("unanswered:{conv3}");
        assert!(keys(&db, "unanswered").contains(&k3));
        dismiss_nudge(&db, &k3).unwrap();
        assert!(!keys(&db, "unanswered").contains(&k3));
        mk_msg(&db, &conv3, "out", 4 * DAY);
        assert!(!keys(&db, "unanswered").contains(&k3));
        set_state(
            &db,
            "UPDATE nudge_state SET last_fired_at = ? WHERE key = ?",
            &k3,
            now_millis() - 14 * DAY,
        );
        mk_msg(&db, &conv3, "in", 12 * DAY);
        mk_msg(&db, &conv3, "out", 12 * DAY - 3_600_000);
        assert!(keys(&db, "unanswered").contains(&k3));
        // Validation.
        assert!(snooze_nudge(&db, "stale:nope", 99.0).is_err());
        assert!(snooze_nudge(&db, "bogus-key", 3.0).is_err());
        assert_eq!(
            dismiss_nudge(&db, "stale:does-not-exist").unwrap_err(),
            "not found"
        );
        assert_eq!(
            snooze_nudge(&db, &k, 0.5).unwrap_err(),
            "Snooze 1\u{2013}30 days."
        );
    }

    #[test]
    fn cadence_labels() {
        assert_eq!(cadence_label(None), "Never");
        assert_eq!(cadence_label(Some(0)), "Never");
        assert_eq!(cadence_label(Some(3)), "every 3 days");
        assert_eq!(cadence_label(Some(7)), "Weekly");
        assert_eq!(cadence_label(Some(14)), "every 2 weeks");
        assert_eq!(cadence_label(Some(30)), "monthly");
    }
}

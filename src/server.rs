//! Server routes I+II+III (units 9–11): contacts, Greenroom staged
//! contacts, conversations/groups, messages (send/retry/read/
//! seed-email), appointments/diary, calendar-feed sync/import, invite
//! status/remove/RSVP, shared files + attachment download, relay
//! feeds, settings, Google contacts, harvests, commitments/decisions/
//! suggestions/nudges APIs, manual poll + participant migration, the
//! poll loops (mail/notes/sent/Matrix) and boot repair sweeps — port
//! of the corresponding sections of `src/server.ts`, behavior-verbatim
//! (error strings, status codes, JSON fields, caps).
//!
//! Deviations, all in corners the TS gets from the JS/Bun runtime:
//! - A JSON body that is not an object (`null`, a bare string/number)
//!   reads as `{}` here; the TS throws a TypeError on `b.name` for
//!   `null` and on `"k" in b` for primitives (500 with an engine
//!   message). Arrays behave the same as the TS (named fields absent).
//! - Multipart parse failures report a fixed message; Bun's formData
//!   error text is runtime-specific. Well-formed browser uploads parse
//!   identically (field/file order, per-file 25 MB check as encountered,
//!   10-file cap after).
//! - Invite/diary dates parse through the ISO subset (`parse_iso_millis`)
//!   rather than the full JS `Date` grammar; the frontend sends ISO.
//! - `String.slice` caps count chars, not UTF-16 code units (same
//!   approximation db.rs already makes).
//! - The "Agent unreachable: …" notice carries the transport error's
//!   own text (Bun: "ECONNREFUSED: Unable to connect…", here the OS
//!   error string), as the TS carries Bun's.
//! - The Google redirect URI is built from the Host header over plain
//!   HTTP (Bun builds it from req.url; there is no TLS listener).
//! - Poll timers are detached threads with the TS cadences; a poll
//!   that overruns its interval delays the next one instead of
//!   overlapping it (setInterval would overlap).

use crate::app::AppState;
use crate::calfeed::{fetch_ical_feed, preview_from_feed_text};
use crate::commitments::{
    confirm_suggestion, create_commitment, create_decision, delete_commitment, delete_decision,
    dismiss_suggestion, export_csv, export_json, list_all_commitments, list_all_decisions,
    list_commitments, list_decisions, list_due_commitments, list_suggestions, patch_commitment,
    patch_decision, record_nudge, sweep_expired_suggestions, teach_from_manual, track_message,
    CommitmentPatch, ConfirmOpts, DecisionPatch, NewCommitment, NewDecision,
};
use crate::config::Settings;
use crate::db::{
    is_staged_member_id, norm_gv_digits, Contact, ContactPatch, Conversation, Db, DbError, Message,
    NewAppointment, NewContact, NewMessage, NewStagedContact, StagedContact, MAX_PEOPLE,
    MAX_STAGED,
};
use crate::fetch::{fetch, js_number, js_string, js_string_or_empty, js_truthy, FetchErrorKind};
use crate::http::{Request, Response};
use crate::ical::{build_ics, new_event_uid, parse_ics, BuildIcsOpts};
use crate::imap::{
    extract_email, fetch_inbox_body, fetch_inbox_message_id, fetch_mail_attachments,
    fetch_sent_mail, fetch_unseen, gv_number_from, harvest_recent_sms, harvest_sent_contacts,
    latest_email_with, latest_gv_forward, lookup_envelopes_by_message_id, parse_gv_number,
    parse_missed_call, strip_email_quotes, strip_gv_footer, validate_imap, ImapConfig, ImapError,
    SentMailItem, UnseenMail,
};
use crate::matrix::{
    matrix_rooms, matrix_send, matrix_sync, validate_matrix, MatrixConfig, MatrixError,
};
use crate::nudges::{dismiss_nudge, list_nudges, snooze_nudge};
use crate::smtp::{
    gv_gateway_address, new_message_id, send_mail, validate_smtp, MailAttachment, SendMailOpts,
    SmtpConfig, SmtpError,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

// ---------- errors (`errMsg` / `atErr`) ----------

#[derive(Debug)]
pub enum ApiError {
    /// A plain `Error` — 500 with its message.
    Plain(String),
    Smtp(SmtpError),
    Imap(ImapError),
    Matrix(MatrixError),
}

pub type ApiResult<T> = Result<T, ApiError>;

impl From<DbError> for ApiError {
    fn from(e: DbError) -> ApiError {
        ApiError::Plain(e.0)
    }
}
impl From<SmtpError> for ApiError {
    fn from(e: SmtpError) -> ApiError {
        ApiError::Smtp(e)
    }
}
impl From<ImapError> for ApiError {
    fn from(e: ImapError) -> ApiError {
        ApiError::Imap(e)
    }
}
impl From<MatrixError> for ApiError {
    fn from(e: MatrixError) -> ApiError {
        ApiError::Matrix(e)
    }
}
impl From<std::io::Error> for ApiError {
    fn from(e: std::io::Error) -> ApiError {
        ApiError::Plain(e.to_string())
    }
}

fn plain<T>(msg: impl Into<String>) -> ApiResult<T> {
    Err(ApiError::Plain(msg.into()))
}

/// `atErr(e)` as (status, message): IMAP/SMTP 401/400 pass through, the
/// rest is 502; Matrix 401/403 collapse to the fixed token message.
fn at_err_parts(e: &ApiError) -> (u16, String) {
    match e {
        ApiError::Smtp(err) => mail_err_parts(err.status, &err.message),
        ApiError::Imap(err) => mail_err_parts(err.status, &err.message),
        ApiError::Matrix(err) => {
            if err.status == 401 || err.status == 403 {
                (
                    401,
                    "Matrix rejected that token — check it in Settings".to_string(),
                )
            } else if err.status == 400 {
                (400, err.message.clone())
            } else {
                (502, err.message.clone())
            }
        }
        ApiError::Plain(m) => (500, m.clone()),
    }
}

fn mail_err_parts(status: i64, message: &str) -> (u16, String) {
    if status == 401 || status == 400 {
        (status as u16, message.to_string())
    } else {
        (502, message.to_string())
    }
}

fn message_of(e: &ApiError) -> String {
    match e {
        ApiError::Plain(m) => m.clone(),
        ApiError::Smtp(x) => x.message.clone(),
        ApiError::Imap(x) => x.message.clone(),
        ApiError::Matrix(x) => x.message.clone(),
    }
}

pub fn at_err(e: ApiError) -> Response {
    let (status, message) = at_err_parts(&e);
    Response::error(status, &message)
}

fn json_resp(status: u16, v: Value) -> Response {
    Response::json(status, &v)
}

fn err_resp(status: u16, msg: &str) -> Response {
    Response::error(status, msg)
}

// ---------- JS value helpers ----------

/// `readBody`: parsed JSON, `{}` on any failure.
fn read_body(req: &Request) -> Value {
    serde_json::from_slice(&req.body).unwrap_or_else(|_| json!({}))
}

/// `b.key` (undefined when absent or `b` is not an object).
fn field<'a>(b: &'a Value, key: &str) -> Option<&'a Value> {
    b.as_object().and_then(|o| o.get(key))
}

/// `"key" in b`.
fn has_field(b: &Value, key: &str) -> bool {
    b.as_object().map(|o| o.contains_key(key)).unwrap_or(false)
}

/// `String(b.key || "")`.
fn str_or_empty(b: &Value, key: &str) -> String {
    js_string_or_empty(field(b, key))
}

/// `String(b.key ?? "")`.
fn str_nullish(b: &Value, key: &str) -> String {
    match field(b, key) {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    }
}

/// JS `String.prototype.trim` (Rust trim covers the same whitespace set
/// for the inputs Relay sees).
fn js_trim(s: &str) -> &str {
    s.trim()
}

/// JS `slice(0, n)` approximated by chars (see module header).
fn js_slice(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// `decodeURIComponent` — strict: bad `%` escapes or invalid UTF-8 are
/// the JS URIError ("URI malformed"), which the TS surfaces as a 500.
fn decode_uri_component(s: &str) -> ApiResult<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = |b: u8| -> Option<u8> {
                match b {
                    b'0'..=b'9' => Some(b - b'0'),
                    b'a'..=b'f' => Some(b - b'a' + 10),
                    b'A'..=b'F' => Some(b - b'A' + 10),
                    _ => None,
                }
            };
            match (
                bytes.get(i + 1).copied().and_then(hex),
                bytes.get(i + 2).copied().and_then(hex),
            ) {
                (Some(hi), Some(lo)) => {
                    out.push(hi * 16 + lo);
                    i += 3;
                }
                _ => return plain("URI malformed"),
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ApiError::Plain("URI malformed".to_string()))
}

fn db(state: &AppState) -> ApiResult<&Db> {
    match &state.db {
        Some(db) => Ok(db),
        // Main always opens the DB at boot; only bare test states lack one.
        None => plain("database not open"),
    }
}

fn settings(state: &AppState) -> Settings {
    crate::read_lock(&state.settings).clone()
}

// ---------- contact presentation helpers ----------

const AVATAR_COLORS: [&str; 8] = [
    "#0a84ff", "#30d158", "#ff9f0a", "#ff453a", "#bf5af2", "#64d2ff", "#ffd60a", "#ff6482",
];

/// `pickColor`: h = h*31 + first UTF-16 unit of each code point.
pub fn pick_color(name: &str) -> &'static str {
    let mut h: u32 = 0;
    for ch in name.chars() {
        let code = ch.encode_utf16(&mut [0u16; 2])[0] as u32;
        h = h.wrapping_mul(31).wrapping_add(code);
    }
    AVATAR_COLORS[(h % AVATAR_COLORS.len() as u32) as usize]
}

/// MD5 (RFC 1321), hand-rolled for Gravatar URLs — no crypto crate.
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0): (u32, u32, u32, u32) =
        (0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476);
    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let tmp = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(tmp.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            out.push_str(&format!("{byte:02x}"));
        }
    }
    out
}

/// `avatarUrl`: Gravatar for an email (d=404 so missing ones 404).
pub fn avatar_url(email: &str) -> Option<String> {
    let e = js_trim(email).to_lowercase();
    if e.is_empty() || !e.contains('@') {
        return None;
    }
    Some(format!(
        "https://www.gravatar.com/avatar/{}?s=128&d=404",
        md5_hex(e.as_bytes())
    ))
}

fn is_photo_data_url(s: &str) -> bool {
    // /^data:image\/(jpeg|png|webp|gif);base64,/
    let Some(rest) = s.strip_prefix("data:image/") else {
        return false;
    };
    ["jpeg", "png", "webp", "gif"].iter().any(|t| {
        rest.strip_prefix(t)
            .map(|r| r.starts_with(";base64,"))
            .unwrap_or(false)
    })
}

/// `avatarFor`: the contact's custom photo wins, then Gravatar.
pub fn avatar_for(c: &Contact) -> Option<String> {
    if is_photo_data_url(&c.photo) {
        Some(c.photo.clone())
    } else {
        avatar_url(&c.email)
    }
}

/// `cleanPhoto`: image data URL, ~400KB cap; None = invalid, Some("") = clear.
fn clean_photo(v: Option<&Value>) -> Option<String> {
    let s = match v {
        None | Some(Value::Null) => String::new(),
        Some(v) => js_string(v),
    };
    if s.is_empty() {
        return Some(String::new());
    }
    if s.chars().count() > 550_000 {
        return None;
    }
    // /^data:image\/(jpeg|png|webp|gif);base64,[A-Za-z0-9+/=]+$/
    let Some(rest) = s.strip_prefix("data:image/") else {
        return None;
    };
    for t in ["jpeg", "png", "webp", "gif"] {
        if let Some(payload) = rest
            .strip_prefix(t)
            .and_then(|r| r.strip_prefix(";base64,"))
        {
            if !payload.is_empty()
                && payload
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '='))
            {
                return Some(s);
            }
            return None;
        }
    }
    None
}

/// `parseCadence`: 3/7/14/30 days, or null for "never"; `fallback` when
/// the value is absent entirely.
fn parse_cadence(v: Option<&Value>, fallback: Option<i64>) -> Result<Option<i64>, String> {
    let Some(v) = v else {
        return Ok(fallback);
    };
    if v.is_null() || v.as_str() == Some("") {
        return Ok(None);
    }
    let n = js_number(v);
    if n == 0.0 {
        return Ok(None);
    }
    if [3.0, 7.0, 14.0, 30.0].contains(&n) {
        return Ok(Some(n as i64));
    }
    Err("Cadence must be 3, 7, 14 or 30 days — or never.".to_string())
}

/// `sanitizeContact`: strip agent credentials; presence booleans only.
fn sanitize_contact(c: &Contact) -> Value {
    let mut v = serde_json::to_value(c).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut o) = v {
        o.remove("agent_url");
        o.remove("agent_secret");
        o.insert("agent_url_set".to_string(), json!(!c.agent_url.is_empty()));
        o.insert(
            "has_agent_secret".to_string(),
            json!(!c.agent_secret.is_empty()),
        );
    }
    v
}

/// `contactChannels`: which channels a contact has addresses for.
pub fn contact_channels(c: &Contact) -> Vec<&'static str> {
    if c.kind == "agent" {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !c.email.is_empty() {
        out.push("email");
    }
    if norm_gv_digits(&c.gv_number).len() == 10 {
        out.push("sms");
    }
    if !c.matrix_room_id.is_empty() {
        out.push("matrix");
    }
    out
}

/// `conversationChannels`: which channels can actually send right now.
pub fn conversation_channels(
    settings: &Settings,
    conv: &Conversation,
    members: &[Contact],
) -> Vec<&'static str> {
    let mut out = Vec::new();
    if members.is_empty() {
        return out;
    }
    if members.iter().any(|m| m.kind == "agent") {
        return vec!["agent"];
    }
    if settings.smtp_ready() && members.iter().all(|m| !m.email.is_empty()) {
        out.push("email");
    }
    if settings.smtp_ready()
        && members
            .iter()
            .all(|m| norm_gv_digits(&m.gv_number).len() == 10)
    {
        out.push("sms");
    }
    if settings.matrix_ready() {
        if conv.is_group != 0 {
            if !conv.matrix_room_id.is_empty() {
                out.push("matrix");
            }
        } else if members.iter().all(|m| !m.matrix_room_id.is_empty()) {
            out.push("matrix");
        }
    }
    out
}

/// `channelHints`: why a channel is unavailable, shown in the UI.
pub fn channel_hints(settings: &Settings, conv: &Conversation, members: &[Contact]) -> Value {
    let (mut email, mut sms, mut matrix) = (String::new(), String::new(), String::new());
    if !settings.smtp_ready() {
        email = "Add SMTP in Settings to send email.".to_string();
        sms = "Add SMTP in Settings to send SMS via Google Voice.".to_string();
    } else {
        let no_email: Vec<&str> = members
            .iter()
            .filter(|m| m.email.is_empty())
            .map(|m| m.name.as_str())
            .collect();
        if !no_email.is_empty() {
            email = format!("No email address for: {}.", no_email.join(", "));
        }
        let no_sms: Vec<&str> = members
            .iter()
            .filter(|m| norm_gv_digits(&m.gv_number).len() != 10)
            .map(|m| m.name.as_str())
            .collect();
        if !no_sms.is_empty() {
            sms = format!("No Google Voice number for: {}.", no_sms.join(", "));
        }
    }
    if !settings.matrix_ready() {
        matrix = "Add Matrix in Settings to message over Matrix.".to_string();
    } else if conv.is_group != 0 {
        if conv.matrix_room_id.is_empty() {
            matrix = "Pick a Matrix room for this group in its settings.".to_string();
        }
    } else {
        let no_mx: Vec<&str> = members
            .iter()
            .filter(|m| m.matrix_room_id.is_empty())
            .map(|m| m.name.as_str())
            .collect();
        if !no_mx.is_empty() {
            matrix = format!("No Matrix room set for: {}.", no_mx.join(", "));
        }
    }
    json!({ "email": email, "sms": sms, "matrix": matrix, "agent": "" })
}

// ---------- attachments on disk ----------

pub const MAX_FILES_PER_MESSAGE: usize = 10;
pub const MAX_FILE_BYTES: usize = 25 * 1024 * 1024;

fn attach_dir(state: &AppState) -> PathBuf {
    state.data_dir.join("attachments")
}

fn attachment_path(state: &AppState, id: &str) -> PathBuf {
    attach_dir(state).join(id)
}

/// `saveMessageAttachments`: metadata rows + bytes under
/// `<data>/attachments/<id>`; a half-written batch rolls back so no
/// orphan rows (or rows pointing at missing bytes) survive.
fn save_message_attachments(
    state: &AppState,
    message_id: &str,
    files: &[MailAttachment],
) -> ApiResult<Vec<crate::db::Attachment>> {
    let db = db(state)?;
    // Bun.write(ATTACH_DIR + "/.keep", "") — ensure the dir exists. This
    // one is outside the TS try, so its failure propagates as-is.
    fs::create_dir_all(attach_dir(state))?;
    fs::write(attach_dir(state).join(".keep"), b"")?;
    let mut saved = Vec::new();
    let result = (|| -> ApiResult<()> {
        for f in files {
            let filename = if f.filename.is_empty() {
                "file".to_string()
            } else {
                js_slice(&f.filename, 120)
            };
            let mime = if f.mime.is_empty() {
                "application/octet-stream".to_string()
            } else {
                js_slice(&f.mime, 120)
            };
            let row = db.insert_attachment(message_id, &filename, &mime, f.data.len() as i64)?;
            fs::write(attachment_path(state, &row.id), &f.data)?;
            saved.push(row);
        }
        Ok(())
    })();
    if let Err(e) = result {
        for row in &saved {
            let _ = db.with_conn(|conn| {
                conn.execute(
                    "DELETE FROM attachments WHERE id = ?",
                    rusqlite::params![row.id],
                )?;
                Ok(())
            });
        }
        remove_attachment_files(
            state,
            &saved.iter().map(|r| r.id.clone()).collect::<Vec<_>>(),
        );
        return Err(e);
    }
    Ok(saved)
}

/// `removeAttachmentFiles`: best-effort unlink, already-gone is fine.
fn remove_attachment_files(state: &AppState, ids: &[String]) {
    for id in ids {
        let _ = fs::remove_file(attachment_path(state, id));
    }
}

/// `withAttachments`: embed each message's file metadata + first
/// appointment (no bytes) for the UI.
fn with_attachments(db: &Db, msgs: &[Message]) -> ApiResult<Value> {
    let ids: Vec<String> = msgs.iter().map(|m| m.id.clone()).collect();
    let all = db.list_attachments_for_messages(&ids)?;
    let mut by_msg: HashMap<String, Vec<Value>> = HashMap::new();
    for a in &all {
        by_msg
            .entry(a.message_id.clone())
            .or_default()
            .push(serde_json::to_value(a).unwrap_or(Value::Null));
    }
    let appts = db.get_appointments_for_messages(&ids)?;
    let out: Vec<Value> = msgs
        .iter()
        .map(|m| {
            let mut v = serde_json::to_value(m).unwrap_or_else(|_| json!({}));
            if let Value::Object(ref mut o) = v {
                o.insert(
                    "attachments".to_string(),
                    Value::Array(by_msg.get(&m.id).cloned().unwrap_or_default()),
                );
                o.insert(
                    "appointment".to_string(),
                    appts
                        .get(&m.id)
                        .map(|a| serde_json::to_value(a).unwrap_or(Value::Null))
                        .unwrap_or(Value::Null),
                );
            }
            v
        })
        .collect();
    Ok(Value::Array(out))
}

// ---------- sending ----------

/// `insertTracked`: insert + suggestion analysis; analysis never throws
/// into the caller.
fn insert_tracked(db: &Db, m: NewMessage) -> ApiResult<Message> {
    let msg = db.insert_message(m)?;
    if let Err(e) = track_message(db, &msg) {
        eprintln!("suggestion analysis failed: {e}");
    }
    Ok(msg)
}

/// `recordSent`: on a retry, flip the original failed row to sent
/// instead of inserting a duplicate.
fn record_sent(db: &Db, retry_of: Option<&str>, rec: NewMessage) -> ApiResult<Message> {
    let Some(retry_id) = retry_of else {
        return insert_tracked(db, rec);
    };
    let msg = db.mark_message_sent(
        retry_id,
        &rec.channel,
        &rec.body,
        &rec.subject,
        &rec.external_id,
        rec.message_id.as_deref().unwrap_or(""),
    )?;
    // TS: the row is assumed present (retry checked it); a vanished row
    // would throw on trackMessage(undefined) inside its try, then return
    // undefined. Here that is a plain 500.
    let Some(msg) = msg else {
        return plain("message not found");
    };
    if let Err(e) = track_message(db, &msg) {
        eprintln!("suggestion analysis failed: {e}");
    }
    Ok(msg)
}

struct GvReply {
    message_id: String,
    from: String,
    subject: String,
}

/// `gvReplyFor`: newest GV forward recorded for a 10-digit number.
fn gv_reply_for(db: &Db, gv_number: &str) -> Option<GvReply> {
    let d = norm_gv_digits(gv_number);
    if d.len() != 10 {
        return None;
    }
    let raw = db.kv_get(&format!("gv:reply:{d}")).ok()?;
    let r: Value = serde_json::from_str(if raw.is_empty() { "null" } else { &raw }).ok()?;
    let message_id = r.get("messageId")?.as_str()?;
    let from = r.get("from")?.as_str()?;
    if message_id.is_empty() || from.is_empty() {
        return None;
    }
    let message_id: String = message_id
        .chars()
        .filter(|c| *c != '\r' && *c != '\n')
        .collect();
    if message_id.is_empty() {
        return None;
    }
    Some(GvReply {
        message_id,
        from: from.to_string(),
        subject: r
            .get("subject")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    })
}

/// `outboundMessageId`: reuse the failed row's on retry so the
/// Sent-folder copy stays recognizable as the same message.
fn outbound_message_id(db: &Db, retry_of: Option<&str>) -> ApiResult<String> {
    if let Some(id) = retry_of {
        if let Some(row) = db.get_message(id)? {
            if !row.message_id.is_empty() {
                return Ok(row.message_id);
            }
        }
    }
    Ok(new_message_id())
}

fn strip_re_prefix(subject: &str) -> String {
    // /^Re:\s*/i
    let lower = subject.to_lowercase();
    if lower.starts_with("re:") {
        subject[3..].trim_start().to_string()
    } else {
        subject.to_string()
    }
}

/// `sendConversationMessage`: email / SMS-via-GV / Matrix send + record.
#[allow(clippy::too_many_arguments)]
fn send_conversation_message(
    state: &AppState,
    settings: &Settings,
    conv_id: &str,
    channel: &str,
    body: &str,
    subject: &str,
    in_reply_to_msg_id: Option<&str>,
    retry_of: Option<&str>,
    attachments: &[MailAttachment],
) -> ApiResult<Message> {
    let db = db(state)?;
    let Some(conv) = db.get_conversation(conv_id)? else {
        return plain("Conversation not found.");
    };
    let members = db.conversation_members(conv_id)?;
    let text = js_trim(body);
    if text.is_empty() && attachments.is_empty() {
        return plain("Write a message first.");
    }
    let ok = conversation_channels(settings, &conv, &members);
    if !ok.contains(&channel) {
        return plain("That channel isn't available here right now.");
    }
    if !attachments.is_empty() && channel != "email" {
        return plain("Files can only be sent by email for now.");
    }

    if channel == "email" {
        let to: Vec<String> = members.iter().map(|m| m.email.clone()).collect();
        let mut in_reply_to: Option<String> = None;
        let mut subj = {
            let s = js_trim(subject);
            if !s.is_empty() {
                s.to_string()
            } else if conv.is_group != 0 {
                conv.name.clone()
            } else {
                format!(
                    "Message for {}",
                    members.first().map(|m| m.name.as_str()).unwrap_or("you")
                )
            }
        };
        if let Some(orig_id) = in_reply_to_msg_id {
            if let Some(orig) = db.get_message_in_conversation(orig_id, conv_id)? {
                if !orig.message_id.is_empty() {
                    in_reply_to = Some(orig.message_id.clone());
                    let base = if orig.subject.is_empty() {
                        subj.clone()
                    } else {
                        orig.subject.clone()
                    };
                    subj = format!("Re: {}", strip_re_prefix(&base));
                }
            }
        }
        let mid = outbound_message_id(db, retry_of)?;
        send_mail(
            &SmtpConfig::from_settings(settings),
            &SendMailOpts {
                to,
                subject: subj.clone(),
                text: text.to_string(),
                in_reply_to,
                message_id: Some(mid.clone()),
                attachments: attachments.to_vec(),
            },
        )?;
        let sent = record_sent(
            db,
            retry_of,
            NewMessage {
                conversation_id: conv_id.to_string(),
                channel: channel.to_string(),
                direction: "out".to_string(),
                body: text.to_string(),
                subject: subj,
                external_id: String::new(),
                status: "sent".to_string(),
                message_id: Some(mid),
                ..Default::default()
            },
        )?;
        if !attachments.is_empty() && retry_of.is_none() {
            // If persistence fails after a good send, don't report
            // failure — the mail went out with the files.
            if let Err(e) = save_message_attachments(state, &sent.id, attachments) {
                println!(
                    "warning: sent message {} but could not store its attachments: {}",
                    sent.id,
                    message_of(&e)
                );
            }
        }
        return Ok(sent);
    }

    if channel == "sms" {
        // GV only delivers mail sent as a reply to its last forward for
        // that number; 1:1 texts thread under the newest forward seen.
        let mut to: Vec<String> = members
            .iter()
            .map(|m| gv_gateway_address(&m.gv_number, false))
            .collect();
        let mut subj = "sms".to_string();
        let mut in_reply_to: Option<String> = None;
        if members.len() == 1 {
            let digits = norm_gv_digits(&members[0].gv_number);
            let mut rec = gv_reply_for(db, &members[0].gv_number);
            if rec.is_none() && settings.imap_ready() {
                if let Ok(Some(live)) =
                    latest_gv_forward(&ImapConfig::from_settings(settings), &digits, 30)
                {
                    let _ = db.kv_set(
                        &format!("gv:reply:{digits}"),
                        &json!({
                            "messageId": live.message_id,
                            "from": live.from,
                            "subject": live.subject,
                        })
                        .to_string(),
                    );
                    rec = Some(GvReply {
                        message_id: live.message_id,
                        from: live.from,
                        subject: live.subject,
                    });
                }
            }
            if let Some(rec) = rec {
                // Keep the gateway token's original case.
                let reply_addr = match (rec.from.find('<'), rec.from.rfind('>')) {
                    (Some(a), Some(b)) if b > a + 1 => js_trim(&rec.from[a + 1..b]).to_string(),
                    _ => js_trim(&rec.from).to_string(),
                };
                if !reply_addr.is_empty() {
                    to = vec![reply_addr];
                    in_reply_to = Some(rec.message_id);
                    if !rec.subject.is_empty() {
                        subj = format!("Re: {}", strip_re_prefix(&rec.subject));
                    }
                }
            }
        }
        let mid = outbound_message_id(db, retry_of)?;
        send_mail(
            &SmtpConfig::from_settings(settings),
            &SendMailOpts {
                to,
                subject: subj,
                text: text.to_string(),
                in_reply_to,
                message_id: Some(mid.clone()),
                attachments: Vec::new(),
            },
        )?;
        return record_sent(
            db,
            retry_of,
            NewMessage {
                conversation_id: conv_id.to_string(),
                channel: channel.to_string(),
                direction: "out".to_string(),
                body: text.to_string(),
                subject: String::new(),
                external_id: String::new(),
                status: "sent".to_string(),
                message_id: Some(mid),
                ..Default::default()
            },
        );
    }

    // matrix (any other channel lands here too, as in the TS)
    let room_id = if conv.is_group != 0 {
        conv.matrix_room_id.clone()
    } else {
        members
            .first()
            .map(|m| m.matrix_room_id.clone())
            .unwrap_or_default()
    };
    let event_id = matrix_send(&MatrixConfig::from_settings(settings), &room_id, text)?;
    record_sent(
        db,
        retry_of,
        NewMessage {
            conversation_id: conv_id.to_string(),
            channel: channel.to_string(),
            direction: "out".to_string(),
            body: text.to_string(),
            subject: String::new(),
            external_id: format!("matrix:{event_id}"),
            status: "sent".to_string(),
            ..Default::default()
        },
    )
}

/// `extractAgentText`: JSON `text`/`reply`/bare string, else raw body.
fn extract_agent_text(raw: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
        match &parsed {
            Value::Object(o) => {
                if let Some(t) = o.get("text").and_then(Value::as_str) {
                    return js_trim(t).to_string();
                }
                if let Some(t) = o.get("reply").and_then(Value::as_str) {
                    return js_trim(t).to_string();
                }
            }
            Value::String(s) => return js_trim(s).to_string(),
            _ => {}
        }
    }
    js_trim(raw).to_string()
}

const AGENT_ATTACHMENT_NOTICE: &str =
    "📎 Relay v1 is text-only — I got your message, but I can't see attachments yet.";

/// `sendAgentMessage`: chat 1:1 with an AI agent contact over plain
/// HTTP. The outbound row is recorded first; failures surface as an
/// inbound "Agent unreachable: …" notice. URL/secret never logged.
fn send_agent_message(
    state: &AppState,
    conv_id: &str,
    body: &str,
    attachments: &[MailAttachment],
) -> ApiResult<Message> {
    let db = db(state)?;
    let Some(_conv) = db.get_conversation(conv_id)? else {
        return plain("Conversation not found.");
    };
    let members = db.conversation_members(conv_id)?;
    let Some(agent) = members.iter().find(|m| m.kind == "agent") else {
        return plain("That agent has no endpoint set.");
    };
    if agent.agent_url.is_empty() {
        return plain("That agent has no endpoint set.");
    }
    let agent = agent.clone();
    let text = js_trim(body);
    if text.is_empty() && attachments.is_empty() {
        return plain("Write a message first.");
    }

    let out = insert_tracked(
        db,
        NewMessage {
            conversation_id: conv_id.to_string(),
            channel: "agent".to_string(),
            direction: "out".to_string(),
            body: text.to_string(),
            participants: Some(vec![agent.id.clone()]),
            status: "sent".to_string(),
            ..Default::default()
        },
    )?;
    if !attachments.is_empty() {
        save_message_attachments(state, &out.id, attachments)?;
        insert_tracked(
            db,
            NewMessage {
                conversation_id: conv_id.to_string(),
                channel: "agent".to_string(),
                direction: "in".to_string(),
                body: AGENT_ATTACHMENT_NOTICE.to_string(),
                participants: Some(vec![agent.id.clone()]),
                ..Default::default()
            },
        )?;
        if text.is_empty() {
            return Ok(out);
        }
    }

    let mut headers = vec![("content-type".to_string(), "application/json".to_string())];
    if !agent.agent_secret.is_empty() {
        headers.push(("x-agent-secret".to_string(), agent.agent_secret.clone()));
    }
    let req = crate::fetch::Request {
        method: "POST".to_string(),
        headers,
        body: Some(
            json!({ "session": format!("relay:{conv_id}"), "message": text })
                .to_string()
                .into_bytes(),
        ),
    };
    let result = fetch(&agent.agent_url, &req, 30_000).and_then(|res| {
        if !res.ok() {
            return Err(crate::fetch::FetchError {
                kind: FetchErrorKind::Network,
                message: format!("HTTP {}", res.status),
            });
        }
        let reply = js_slice(&extract_agent_text(&res.text()), 20_000);
        if reply.is_empty() {
            return Err(crate::fetch::FetchError {
                kind: FetchErrorKind::Network,
                message: "empty reply".to_string(),
            });
        }
        Ok(reply)
    });
    match result {
        Ok(reply_text) => {
            insert_tracked(
                db,
                NewMessage {
                    conversation_id: conv_id.to_string(),
                    channel: "agent".to_string(),
                    direction: "in".to_string(),
                    body: reply_text,
                    participants: Some(vec![agent.id.clone()]),
                    ..Default::default()
                },
            )?;
            Ok(out)
        }
        Err(e) => {
            let timed_out = e.kind == FetchErrorKind::Timeout
                || e.message.to_lowercase().contains("abort")
                || e.message.to_lowercase().contains("timed out");
            let mut reason = if timed_out {
                "timed out after 30s".to_string()
            } else {
                js_slice(&e.message.replace(&agent.agent_url, "[endpoint]"), 120)
            };
            if reason.is_empty() {
                reason = "unknown error".to_string();
            }
            insert_tracked(
                db,
                NewMessage {
                    conversation_id: conv_id.to_string(),
                    channel: "agent".to_string(),
                    direction: "in".to_string(),
                    body: format!("Agent unreachable: {reason}"),
                    participants: Some(vec![agent.id.clone()]),
                    ..Default::default()
                },
            )?;
            println!("agent \"{}\" unreachable: {reason}", agent.name);
            Ok(out)
        }
    }
}

// ---------- message body parsing (JSON or multipart) ----------

/// `cleanUploadName`.
fn clean_upload_name(name: &str) -> String {
    let base = name.rsplit(['\\', '/']).next().unwrap_or("file");
    let base = if base.is_empty() { "file" } else { base };
    let cleaned: String = base
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '"'))
        .collect();
    let sliced = js_slice(&cleaned, 120);
    if sliced.is_empty() {
        "file".to_string()
    } else {
        sliced
    }
}

fn disposition_param<'a>(disp: &'a str, key: &str) -> Option<String> {
    // form-data; name="x"; filename="y z" — quoted or bare values.
    for part in disp.split(';').skip(1) {
        let part = part.trim();
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case(key) {
                let v = v.trim();
                if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
                    return Some(
                        v[1..v.len() - 1]
                            .replace("\\\"", "\"")
                            .replace("\\\\", "\\"),
                    );
                }
                return Some(v.to_string());
            }
        }
    }
    None
}

/// `readMessageBody`: JSON as before, or multipart/form-data with files.
/// Errors are plain messages; the route maps them to 400.
fn read_message_body(req: &Request) -> Result<(Value, Vec<MailAttachment>), String> {
    let ct = req.header("content-type").unwrap_or("");
    if !ct.contains("multipart/form-data") {
        return Ok((read_body(req), Vec::new()));
    }
    let boundary = ct
        .split(';')
        .skip(1)
        .filter_map(|p| p.trim().split_once('='))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, v)| {
            let v = v.trim();
            if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
                v[1..v.len() - 1].to_string()
            } else {
                v.to_string()
            }
        })
        .filter(|b| !b.is_empty())
        .ok_or_else(|| "Failed to parse multipart form data.".to_string())?;
    let delim = format!("--{boundary}").into_bytes();
    let body = &req.body;
    // Split into segments between delimiters.
    let mut segments: Vec<&[u8]> = Vec::new();
    let mut i = 0usize;
    let mut seg_start: Option<usize> = None;
    while i + delim.len() <= body.len() {
        if &body[i..i + delim.len()] == delim.as_slice() && (i == 0 || body[i - 1] == b'\n') {
            if let Some(start) = seg_start.take() {
                // Segment runs to just before the CRLF preceding delim.
                let mut end = i;
                if end >= 2 && &body[end - 2..end] == b"\r\n" {
                    end -= 2;
                } else if end >= 1 && body[end - 1] == b'\n' {
                    end -= 1;
                }
                segments.push(&body[start..end]);
            }
            let after = i + delim.len();
            if body[after..].starts_with(b"--") {
                break;
            }
            // Skip to the end of the delimiter line.
            let mut j = after;
            while j < body.len() && body[j] != b'\n' {
                j += 1;
            }
            seg_start = Some((j + 1).min(body.len()));
            i = j + 1;
        } else {
            i += 1;
        }
    }
    if segments.is_empty() {
        return Err("Failed to parse multipart form data.".to_string());
    }

    let mut fields = Map::new();
    let mut files: Vec<MailAttachment> = Vec::new();
    for seg in segments {
        // Headers, blank line, content.
        let (head, content) = match find_subslice(seg, b"\r\n\r\n") {
            Some(p) => (&seg[..p], &seg[p + 4..]),
            None => match find_subslice(seg, b"\n\n") {
                Some(p) => (&seg[..p], &seg[p + 2..]),
                None => return Err("Failed to parse multipart form data.".to_string()),
            },
        };
        let head = String::from_utf8_lossy(head);
        let mut disp = "";
        let mut part_ct = "";
        for line in head.lines() {
            if let Some((k, v)) = line.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-disposition") {
                    disp = v.trim();
                } else if k.trim().eq_ignore_ascii_case("content-type") {
                    part_ct = v.trim();
                }
            }
        }
        let Some(name) = disposition_param(disp, "name") else {
            continue;
        };
        match disposition_param(disp, "filename") {
            Some(filename) => {
                if content.len() > MAX_FILE_BYTES {
                    return Err(format!(
                        "\"{}\" is too big — 25 MB max per file.",
                        clean_upload_name(&filename)
                    ));
                }
                files.push(MailAttachment {
                    filename: clean_upload_name(&filename),
                    mime: if part_ct.is_empty() {
                        "application/octet-stream".to_string()
                    } else {
                        part_ct.to_string()
                    },
                    data: content.to_vec(),
                });
            }
            None => {
                fields.insert(
                    name,
                    Value::String(String::from_utf8_lossy(content).into_owned()),
                );
            }
        }
    }
    if files.len() > MAX_FILES_PER_MESSAGE {
        return Err(format!(
            "At most {MAX_FILES_PER_MESSAGE} files per message."
        ));
    }
    Ok((Value::Object(fields), files))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------- inline calendar invitation ----------

struct Invite {
    title: String,
    starts_ms: i64,
    ends_ms: i64,
    starts_iso: String,
    ends_iso: String,
    location: String,
    description: String,
    uid: String,
}

/// `parseInviteParam`: object or JSON string; errors are the TS strings.
fn parse_invite(raw: Option<&Value>) -> Result<Option<Invite>, String> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_null() || raw.as_str() == Some("") {
        return Ok(None);
    }
    let ev: Value = match raw {
        Value::String(s) => {
            let parsed: Value = serde_json::from_str(s)
                .map_err(|_| "That invitation didn't parse — try again.".to_string())?;
            match parsed {
                Value::Object(_) | Value::Array(_) => parsed,
                _ => return Err("That invitation didn't parse — try again.".to_string()),
            }
        }
        Value::Object(_) | Value::Array(_) => raw.clone(),
        _ => return Err("That invitation didn't parse — try again.".to_string()),
    };
    let title = js_trim(&str_or_empty(&ev, "title")).to_string();
    if title.is_empty() {
        return Err("Give the invitation a title.".to_string());
    }
    let starts_raw = {
        let a = str_or_empty(&ev, "starts_at");
        if a.is_empty() {
            str_or_empty(&ev, "startsAt")
        } else {
            a
        }
    };
    let ends_raw = {
        let a = str_or_empty(&ev, "ends_at");
        if a.is_empty() {
            str_or_empty(&ev, "endsAt")
        } else {
            a
        }
    };
    let (Some(starts_ms), Some(ends_ms)) = (
        crate::tz::parse_iso_millis(&starts_raw),
        crate::tz::parse_iso_millis(&ends_raw),
    ) else {
        return Err("Pick a valid start and end time.".to_string());
    };
    if ends_ms <= starts_ms {
        return Err("The end time has to be after the start time.".to_string());
    }
    Ok(Some(Invite {
        title: js_slice(&title, 200),
        starts_ms,
        ends_ms,
        starts_iso: crate::db::iso_from_millis(starts_ms),
        ends_iso: crate::db::iso_from_millis(ends_ms),
        location: js_slice(&str_or_empty(&ev, "location"), 200),
        description: js_slice(&str_or_empty(&ev, "description"), 2000),
        uid: new_event_uid(),
    }))
}

// ---------- contacts routes ----------

fn contact_with_meta(db: &Db, c: &Contact) -> ApiResult<Value> {
    let mut v = sanitize_contact(c);
    if let Value::Object(ref mut o) = v {
        o.insert("channels".to_string(), json!(contact_channels(c)));
        o.insert("conversation_id".to_string(), json!(db.dm_for(&c.id)?.id));
        o.insert("avatar_url".to_string(), json!(avatar_for(c)));
    }
    Ok(v)
}

fn contacts_get(state: &AppState) -> ApiResult<Response> {
    let db = db(state)?;
    let mut contacts = Vec::new();
    for c in db.list_active_contacts()? {
        contacts.push(contact_with_meta(db, &c)?);
    }
    let mut archived = Vec::new();
    for c in db.list_archived_contacts()? {
        archived.push(contact_with_meta(db, &c)?);
    }
    Ok(json_resp(
        200,
        json!({ "contacts": contacts, "archived": archived, "maxPeople": MAX_PEOPLE }),
    ))
}

fn contacts_post(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let name = js_trim(&str_or_empty(&b, "name")).to_string();
    if name.is_empty() {
        return Ok(err_resp(400, "Give them a name."));
    }
    let cadence = match parse_cadence(field(&b, "cadence_days"), Some(7)) {
        Ok(c) => c,
        Err(e) => return Ok(err_resp(400, &e)),
    };
    let Some(photo) = clean_photo(field(&b, "photo")) else {
        return Ok(err_resp(
            400,
            "That photo didn't work — try a JPEG, PNG, WebP or GIF.",
        ));
    };
    let kind = if field(&b, "kind").and_then(Value::as_str) == Some("agent") {
        "agent"
    } else {
        "person"
    };
    let mut agent_url = String::new();
    let mut agent_secret = String::new();
    if kind == "agent" {
        agent_url = js_trim(&str_or_empty(&b, "agent_url")).to_string();
        if !(agent_url.starts_with("http://") || agent_url.starts_with("https://")) {
            return Ok(err_resp(
                400,
                "Give the agent an endpoint URL (http:// or https://).",
            ));
        }
        agent_secret = str_or_empty(&b, "agent_secret");
    }
    if db.count_active_contacts()? >= MAX_PEOPLE {
        return Ok(err_resp(
            400,
            &format!("Your inner circle is full ({MAX_PEOPLE} max). Archive someone else first."),
        ));
    }
    let person = kind != "agent";
    let c = db.create_contact(NewContact {
        name: name.clone(),
        kind: Some(kind.to_string()),
        agent_url: Some(agent_url),
        agent_secret: Some(agent_secret),
        email: if person {
            js_trim(&str_or_empty(&b, "email")).to_lowercase()
        } else {
            String::new()
        },
        gv_number: if person {
            js_trim(&str_or_empty(&b, "gv_number")).to_string()
        } else {
            String::new()
        },
        matrix_id: if person {
            js_trim(&str_or_empty(&b, "matrix_id")).to_string()
        } else {
            String::new()
        },
        matrix_room_id: if person {
            js_trim(&str_or_empty(&b, "matrix_room_id")).to_string()
        } else {
            String::new()
        },
        color: {
            let color = str_or_empty(&b, "color");
            if color.is_empty() {
                pick_color(&name).to_string()
            } else {
                color
            }
        },
        notes: js_trim(&str_or_empty(&b, "notes")).to_string(),
        photo: Some(photo),
        cadence_days: Some(cadence),
        archived: false,
    })?;
    db.dm_for(&c.id)?;
    Ok(json_resp(201, json!({ "contact": sanitize_contact(&c) })))
}

fn contact_get(state: &AppState, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let Some(c) = db.get_contact(id)? else {
        return Ok(err_resp(404, "not found"));
    };
    Ok(json_resp(
        200,
        json!({ "contact": contact_with_meta(db, &c)? }),
    ))
}

fn contact_patch(state: &AppState, req: &Request, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let Some(cur) = db.get_contact(id)? else {
        return Ok(err_resp(404, "not found"));
    };
    let mut patch = ContactPatch::default();
    for k in [
        "name",
        "email",
        "gv_number",
        "matrix_id",
        "matrix_room_id",
        "color",
        "notes",
    ] {
        if has_field(&b, k) {
            let v = js_trim(&str_nullish(&b, k)).to_string();
            match k {
                "name" => patch.name = Some(v),
                "email" => patch.email = Some(v),
                "gv_number" => patch.gv_number = Some(v),
                "matrix_id" => patch.matrix_id = Some(v),
                "matrix_room_id" => patch.matrix_room_id = Some(v),
                "color" => patch.color = Some(v),
                _ => patch.notes = Some(v),
            }
        }
    }
    if has_field(&b, "archived") {
        let v = field(&b, "archived");
        patch.archived = Some(
            v == Some(&Value::Bool(true))
                || v.and_then(Value::as_f64) == Some(1.0)
                || v.and_then(Value::as_str) == Some("1"),
        );
    }
    if has_field(&b, "cadence_days") {
        match parse_cadence(field(&b, "cadence_days"), Some(cur.cadence().unwrap_or(7))) {
            Ok(c) => patch.cadence_days = Some(c),
            Err(e) => return Ok(err_resp(400, &e)),
        }
    }
    if has_field(&b, "photo") {
        let Some(photo) = clean_photo(field(&b, "photo")) else {
            return Ok(err_resp(
                400,
                "That photo didn't work — try a JPEG, PNG, WebP or GIF.",
            ));
        };
        patch.photo = Some(photo);
    }
    if let Some(email) = &patch.email {
        if !email.is_empty() {
            patch.email = Some(email.to_lowercase());
        }
    }
    if patch.name.as_deref() == Some("") {
        return Ok(err_resp(400, "Give them a name."));
    }
    if patch.archived == Some(false)
        && cur.archived == 1
        && db.count_active_contacts()? >= MAX_PEOPLE
    {
        return Ok(err_resp(
            400,
            &format!("Your inner circle is full ({MAX_PEOPLE} max). Archive someone else first."),
        ));
    }
    // kind / agent fields with __KEEP__ semantics: absent or "__KEEP__"
    // keeps the stored value, "" clears, else sets.
    let mut kind = if cur.kind == "agent" {
        "agent"
    } else {
        "person"
    };
    if has_field(&b, "kind") && field(&b, "kind").and_then(Value::as_str) != Some("__KEEP__") {
        kind = if field(&b, "kind").and_then(Value::as_str) == Some("agent") {
            "agent"
        } else {
            "person"
        };
    }
    let mut agent_url = cur.agent_url.clone();
    let mut agent_secret = cur.agent_secret.clone();
    if has_field(&b, "agent_url")
        && field(&b, "agent_url").and_then(Value::as_str) != Some("__KEEP__")
    {
        agent_url = js_trim(&str_nullish(&b, "agent_url")).to_string();
    }
    if has_field(&b, "agent_secret")
        && field(&b, "agent_secret").and_then(Value::as_str) != Some("__KEEP__")
    {
        agent_secret = str_nullish(&b, "agent_secret");
    }
    if kind == "agent" {
        if !(agent_url.starts_with("http://") || agent_url.starts_with("https://")) {
            return Ok(err_resp(
                400,
                "Give the agent an endpoint URL (http:// or https://).",
            ));
        }
        patch.agent_url = Some(agent_url);
        patch.agent_secret = Some(agent_secret);
    } else {
        patch.agent_url = Some(String::new());
        patch.agent_secret = Some(String::new());
    }
    patch.kind = Some(kind.to_string());
    let Some(c) = db.update_contact(id, patch)? else {
        return Ok(err_resp(404, "not found"));
    };
    Ok(json_resp(200, json!({ "contact": sanitize_contact(&c) })))
}

fn contact_delete(state: &AppState, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let removed = db.delete_contact(id)?;
    remove_attachment_files(state, &removed);
    Ok(json_resp(200, json!({ "ok": true })))
}

// ---------- Greenroom (staged contacts) routes ----------

fn staged_json(s: &StagedContact) -> Value {
    let days_left = (((s.expires_at - crate::db::now_millis()) as f64) / 86_400_000.0)
        .ceil()
        .max(0.0) as i64;
    let mut v = serde_json::to_value(s).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut o) = v {
        o.insert("days_left".to_string(), json!(days_left));
        o.insert("member_id".to_string(), json!(format!("staged:{}", s.id)));
        o.insert("color".to_string(), json!(pick_color(&s.name)));
    }
    v
}

fn staged_draft(s: &StagedContact) -> String {
    let where_ = js_trim(&s.met_where);
    let about = js_trim(&s.met_about);
    if !where_.is_empty() && !about.is_empty() {
        format!("Great meeting you at {where_} — really enjoyed our chat about {about}. Would love to keep the conversation going.")
    } else if !where_.is_empty() {
        format!("Great meeting you at {where_}! Would love to keep the conversation going.")
    } else if !about.is_empty() {
        format!("Great meeting you — really enjoyed our chat about {about}. Would love to keep the conversation going.")
    } else {
        "Great meeting you! Would love to keep the conversation going.".to_string()
    }
}

fn staged_get(state: &AppState) -> ApiResult<Response> {
    let db = db(state)?;
    let staged: Vec<Value> = db.list_staged_contacts()?.iter().map(staged_json).collect();
    Ok(json_resp(
        200,
        json!({ "staged": staged, "maxStaged": MAX_STAGED }),
    ))
}

fn staged_post(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    match db.create_staged_contact(NewStagedContact {
        name: str_or_empty(&b, "name"),
        channel: str_or_empty(&b, "channel"),
        handle: str_or_empty(&b, "handle"),
        met_where: Some(str_or_empty(&b, "met_where")),
        met_about: Some(str_or_empty(&b, "met_about")),
        notes: Some(str_or_empty(&b, "notes")),
    }) {
        Ok(s) => Ok(json_resp(201, json!({ "staged": staged_json(&s) }))),
        Err(e) => Ok(err_resp(400, &e.0)),
    }
}

fn staged_draft_get(state: &AppState, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let Some(s) = db.get_staged_contact(id)? else {
        return Ok(err_resp(404, "not found"));
    };
    Ok(json_resp(200, json!({ "draft": staged_draft(&s) })))
}

fn staged_promote(state: &AppState, req: &Request, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let Some(s) = db.get_staged_contact(id)? else {
        return Ok(err_resp(404, "not found"));
    };
    if s.status != "staged" && s.status != "expired" {
        return Ok(err_resp(404, "not found"));
    }
    let b = read_body(req);
    let archive_id = match field(&b, "archive_id").and_then(Value::as_str) {
        Some(a) if !a.is_empty() => a.to_string(),
        _ => String::new(),
    };
    if db.count_active_contacts()? >= MAX_PEOPLE {
        if archive_id.is_empty() {
            let contacts: Vec<Value> = db
                .list_active_contacts()?
                .iter()
                .map(|c| {
                    json!({
                        "id": c.id, "name": c.name, "color": c.color,
                        "avatar_url": avatar_for(c),
                    })
                })
                .collect();
            return Ok(json_resp(
                409,
                json!({
                    "error": format!(
                        "Your inner circle is full ({MAX_PEOPLE} max). Pick someone to archive and {} takes their place.",
                        s.name
                    ),
                    "contacts": contacts,
                }),
            ));
        }
        match db.get_contact(&archive_id)? {
            Some(ac) if ac.archived == 0 => {}
            _ => {
                return Ok(err_resp(
                    400,
                    "Pick someone in your inner circle to archive.",
                ))
            }
        }
    } else if !archive_id.is_empty() {
        return Ok(err_resp(400, "There's room — no need to archive anyone."));
    }
    // The TS transaction: archive the pick, create the contact, re-point
    // the Greenroom thread's membership, mark promoted — atomically.
    let result = db.with_conn(|conn| {
        conn.execute_batch("BEGIN IMMEDIATE")?;
        let inner = (|| -> Result<Contact, DbError> {
            if !archive_id.is_empty() {
                crate::db::update_contact_conn(
                    conn,
                    &archive_id,
                    ContactPatch {
                        archived: Some(true),
                        ..Default::default()
                    },
                )?;
            }
            let notes = [
                if s.met_where.is_empty() {
                    String::new()
                } else {
                    format!("Met at {}", s.met_where)
                },
                s.met_about.clone(),
                s.notes.clone(),
            ]
            .into_iter()
            .filter(|p| !p.is_empty())
            .collect::<Vec<_>>()
            .join(" — ");
            let c = crate::db::create_contact_conn(
                conn,
                NewContact {
                    name: s.name.clone(),
                    email: if s.channel == "email" {
                        s.handle.clone()
                    } else {
                        String::new()
                    },
                    gv_number: if s.channel == "sms" {
                        s.handle.clone()
                    } else {
                        String::new()
                    },
                    matrix_id: if s.channel == "matrix" {
                        s.handle.clone()
                    } else {
                        String::new()
                    },
                    color: pick_color(&s.name).to_string(),
                    notes,
                    ..Default::default()
                },
            )?;
            conn.execute(
                "UPDATE members SET contact_id = ? WHERE contact_id = ?",
                rusqlite::params![c.id, format!("staged:{}", s.id)],
            )?;
            crate::db::set_staged_status_conn(conn, &s.id, "promoted")?;
            Ok(c)
        })();
        match inner {
            Ok(c) => {
                conn.execute_batch("COMMIT")?;
                Ok(c)
            }
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    });
    match result {
        Ok(contact) => Ok(json_resp(
            201,
            json!({
                "contact": sanitize_contact(&contact),
                "archived": if archive_id.is_empty() { Value::Null } else { json!(archive_id) },
            }),
        )),
        Err(e) => Ok(err_resp(400, &e.0)),
    }
}

fn staged_action(state: &AppState, id: &str, action: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let Some(s) = db.get_staged_contact(id)? else {
        return Ok(err_resp(404, "not found"));
    };
    let result: Result<StagedContact, DbError> = match action {
        "release" => {
            if s.status != "staged" && s.status != "expired" {
                return Ok(err_resp(404, "not found"));
            }
            db.set_staged_status(id, "released").map(|_| StagedContact {
                status: "released".to_string(),
                ..s.clone()
            })
        }
        "extend" => db.extend_staged_contact(id),
        _ => db.restage_staged_contact(id),
    };
    match result {
        Ok(next) => Ok(json_resp(200, json!({ "staged": staged_json(&next) }))),
        Err(e) => {
            let status = if e.0.to_lowercase().contains("already extended") {
                409
            } else {
                400
            };
            Ok(err_resp(status, &e.0))
        }
    }
}

// ---------- conversations routes ----------

fn conversations_get(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let only_archived = req.query_param("archived").as_deref() == Some("1");
    let mut convs = Vec::new();
    for c in db.list_conversations(true)? {
        let archived = c.conversation.archived_flag() != 0;
        if archived != only_archived {
            continue;
        }
        let members = db.conversation_members(&c.conversation.id)?;
        let is_group = c.conversation.is_group != 0;
        let hidden = !is_group && !members.is_empty() && members.iter().all(|x| x.archived == 1);
        if hidden {
            continue;
        }
        convs.push(json!({
            "id": c.conversation.id,
            "title": if is_group {
                c.conversation.name.clone()
            } else {
                members.first().map(|m| m.name.clone()).unwrap_or_else(|| "Conversation".to_string())
            },
            "is_group": is_group,
            "avatar_color": if is_group {
                "#8e8e93".to_string()
            } else {
                members.first().map(|m| m.color.clone()).unwrap_or_else(|| "#8e8e93".to_string())
            },
            "member_count": c.member_count,
            "last_body": c.last_body.clone().unwrap_or_default(),
            "last_at": c.last_at.clone().unwrap_or_else(|| c.conversation.created_at.clone()),
            "last_channel": c.last_channel.clone().unwrap_or_default(),
            "last_direction": c.last_direction.clone().unwrap_or_default(),
            "unread": c.unread,
            "archived": archived,
            "members": members.iter().map(|x| json!({
                "id": x.id, "name": x.name, "color": x.color,
                "avatar_url": avatar_for(x),
            })).collect::<Vec<_>>(),
        }));
    }
    Ok(json_resp(200, json!({ "conversations": convs })))
}

fn conversations_post(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let member_ids: Vec<String> = match field(&b, "member_ids") {
        Some(Value::Array(items)) => items.iter().map(js_string).collect(),
        _ => Vec::new(),
    };
    // Greenroom: a lone staged id opens (or reuses) their 1:1 thread.
    let staged_ids: Vec<&String> = member_ids
        .iter()
        .filter(|id| is_staged_member_id(id))
        .collect();
    if !staged_ids.is_empty() {
        if member_ids.len() != 1 {
            return Ok(err_resp(400, "Greenroom contacts chat 1:1 only."));
        }
        let sid = &staged_ids[0]["staged:".len()..];
        match db.get_staged_contact(sid)? {
            Some(s) if s.status == "staged" || s.status == "expired" => {
                let conv = db.staged_dm_for(&s.id)?;
                return Ok(json_resp(
                    201,
                    json!({ "conversation": serde_json::to_value(&conv).unwrap_or(Value::Null) }),
                ));
            }
            _ => return Ok(err_resp(404, "That Greenroom entry is gone.")),
        }
    }
    for mid in &member_ids {
        if db.get_contact(mid)?.is_none() {
            return Ok(err_resp(400, "Unknown contact in group."));
        }
    }
    match db.create_group(
        &str_or_empty(&b, "name"),
        &member_ids,
        js_trim(&str_or_empty(&b, "matrix_room_id")),
    ) {
        Ok(conv) => Ok(json_resp(
            201,
            json!({ "conversation": serde_json::to_value(&conv).unwrap_or(Value::Null) }),
        )),
        Err(e) => Ok(err_resp(400, &e.0)),
    }
}

fn conversation_get(state: &AppState, conv: &Conversation) -> ApiResult<Response> {
    let db = db(state)?;
    let settings = settings(state);
    let members = db.conversation_members(&conv.id)?;
    let mut v = serde_json::to_value(conv).unwrap_or_else(|_| json!({}));
    if let Value::Object(ref mut o) = v {
        o.insert("is_group".to_string(), json!(conv.is_group != 0));
        o.insert(
            "title".to_string(),
            json!(if conv.is_group != 0 {
                conv.name.clone()
            } else {
                members
                    .first()
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "Conversation".to_string())
            }),
        );
        o.insert(
            "members".to_string(),
            Value::Array(
                members
                    .iter()
                    .map(|x| {
                        let mut mv = sanitize_contact(x);
                        if let Value::Object(ref mut mo) = mv {
                            mo.insert("channels".to_string(), json!(contact_channels(x)));
                            mo.insert("avatar_url".to_string(), json!(avatar_for(x)));
                        }
                        mv
                    })
                    .collect(),
            ),
        );
        o.insert(
            "channels".to_string(),
            json!(conversation_channels(&settings, conv, &members)),
        );
        o.insert(
            "hints".to_string(),
            channel_hints(&settings, conv, &members),
        );
    }
    Ok(json_resp(200, json!({ "conversation": v })))
}

fn conversation_patch(state: &AppState, req: &Request, conv: &Conversation) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let mut name = conv.name.clone();
    let mut room = conv.matrix_room_id.clone();
    if has_field(&b, "name") {
        let n = js_trim(&js_string(field(&b, "name").unwrap())).to_string();
        if !n.is_empty() {
            name = n;
        }
    }
    if has_field(&b, "matrix_room_id") {
        room = js_trim(&js_string(field(&b, "matrix_room_id").unwrap())).to_string();
    }
    if has_field(&b, "archived") {
        let v = field(&b, "archived");
        let archived = v == Some(&Value::Bool(true))
            || v.and_then(Value::as_f64) == Some(1.0)
            || v.and_then(Value::as_str) == Some("1");
        db.set_conversation_archived(&conv.id, archived)?;
    }
    db.update_conversation_fields(&conv.id, &name, &room)?;
    let fresh = db.get_conversation(&conv.id)?;
    Ok(json_resp(
        200,
        json!({ "conversation": fresh.map(|c| serde_json::to_value(&c).unwrap_or(Value::Null)) }),
    ))
}

fn conversation_delete(state: &AppState, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let removed = db.delete_conversation_data(id)?;
    remove_attachment_files(state, &removed);
    Ok(json_resp(200, json!({ "ok": true })))
}

// ---------- messages routes ----------

fn message_retry(state: &AppState, conv_id: &str, msg_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let settings = settings(state);
    let row = db.get_message_in_conversation(msg_id, conv_id)?;
    let Some(row) = row.filter(|r| r.direction == "out" && r.status == "failed") else {
        return Ok(err_resp(400, "That message can't be retried."));
    };
    let result = (|| -> ApiResult<Message> {
        let stored = db.list_attachments_for_messages(std::slice::from_ref(&row.id))?;
        let mut files = Vec::new();
        for a in &stored {
            let data = fs::read(attachment_path(state, &a.id))?;
            if !data.is_empty() {
                files.push(MailAttachment {
                    filename: a.filename.clone(),
                    mime: a.mime.clone(),
                    data,
                });
            }
        }
        send_conversation_message(
            state,
            &settings,
            conv_id,
            &row.channel,
            &row.body,
            &row.subject,
            None,
            Some(&row.id),
            &files,
        )
    })();
    match result {
        Ok(msg) => {
            let v = with_attachments(db, std::slice::from_ref(&msg))?;
            Ok(json_resp(
                200,
                json!({ "message": v.as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null) }),
            ))
        }
        Err(e) => Ok(at_err(e)),
    }
}

fn messages_get(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    // Math.min(Number(limit || 100), 200); a non-integer binds as a
    // SQLite datatype mismatch in Bun, which surfaces as a 500.
    let raw = req.query_param("limit").unwrap_or_default();
    let n = if raw.is_empty() {
        100.0
    } else {
        js_number(&Value::String(raw))
    };
    // Math.min(NaN, 200) is NaN in JS; f64::min would swallow it.
    let limit = if n.is_nan() { n } else { n.min(200.0) };
    if !limit.is_finite() || limit.fract() != 0.0 {
        return plain("datatype mismatch");
    }
    let before = req.query_param("before").filter(|s| !s.is_empty());
    let mut msgs = db.list_messages(conv_id, limit as i64, before.as_deref())?;
    msgs.reverse();
    Ok(json_resp(
        200,
        json!({ "messages": with_attachments(db, &msgs)? }),
    ))
}

fn messages_post(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let settings = settings(state);
    let (b, files) = match read_message_body(req) {
        Ok(pair) => pair,
        Err(e) => return Ok(err_resp(400, &e)),
    };
    let members0 = db.conversation_members(conv_id)?;
    let is_agent_conv = members0.iter().any(|m| m.kind == "agent");
    let channel = field(&b, "channel").and_then(Value::as_str).unwrap_or("");
    if is_agent_conv {
        if channel != "agent" {
            return Ok(err_resp(
                400,
                "This conversation is with an AI agent — just type and send.",
            ));
        }
    } else if !["email", "sms", "matrix"].contains(&channel) {
        return Ok(err_resp(400, "Pick a channel."));
    }
    if !files.is_empty() && channel != "email" && channel != "agent" {
        return Ok(err_resp(
            400,
            "Files can only be sent by email for now — switch to the Email channel to attach them.",
        ));
    }
    let invite = match parse_invite(field(&b, "event")) {
        Ok(i) => i,
        Err(e) => return Ok(err_resp(400, &e)),
    };
    if invite.is_some() && channel != "email" {
        return Ok(err_resp(
            400,
            "Calendar invitations go out by email — switch to the Email channel.",
        ));
    }
    let mut send_files = files.clone();
    if let Some(inv) = &invite {
        let members = db.conversation_members(conv_id)?;
        let ics = build_ics(&BuildIcsOpts {
            uid: inv.uid.clone(),
            summary: inv.title.clone(),
            starts_at: inv.starts_ms,
            ends_at: inv.ends_ms,
            location: if inv.location.is_empty() {
                None
            } else {
                Some(inv.location.clone())
            },
            description: if inv.description.is_empty() {
                None
            } else {
                Some(inv.description.clone())
            },
            organizer: {
                let from = settings.string("smtp", "from");
                if from.is_empty() {
                    None
                } else {
                    Some(from.to_string())
                }
            },
            attendees: members
                .iter()
                .filter(|m| !m.email.is_empty())
                .map(|m| (m.email.clone(), None))
                .collect(),
            ..Default::default()
        });
        send_files.push(MailAttachment {
            filename: "invite.ics".to_string(),
            mime: "text/calendar".to_string(),
            data: ics.into_bytes(),
        });
    }
    let record_invite = |message_id: &str| -> ApiResult<()> {
        if let Some(inv) = &invite {
            if db.get_appointment_by_uid(&inv.uid)?.is_none() {
                db.insert_appointment(NewAppointment {
                    conversation_id: conv_id.to_string(),
                    message_id: Some(message_id.to_string()),
                    uid: Some(inv.uid.clone()),
                    title: inv.title.clone(),
                    starts_at: inv.starts_iso.clone(),
                    ends_at: inv.ends_iso.clone(),
                    location: Some(inv.location.clone()),
                    description: Some(inv.description.clone()),
                    organizer: Some(settings.string("smtp", "from").to_string()),
                    status: Some("sent".to_string()),
                })?;
            }
        }
        Ok(())
    };

    let body_text = {
        let t = str_or_empty(&b, "body");
        if t.is_empty() {
            match &invite {
                Some(inv) => format!("📅 Calendar invitation: {}", inv.title),
                None => t,
            }
        } else {
            t
        }
    };
    let subj_text = {
        let t = str_or_empty(&b, "subject");
        if t.is_empty() {
            match &invite {
                Some(inv) => format!("Invitation: {}", inv.title),
                None => t,
            }
        } else {
            t
        }
    };
    let sent = if is_agent_conv {
        send_agent_message(state, conv_id, &body_text, &send_files)
    } else {
        send_conversation_message(
            state,
            &settings,
            conv_id,
            channel,
            &body_text,
            &subj_text,
            field(&b, "in_reply_to").and_then(Value::as_str),
            None,
            &send_files,
        )
    };
    match sent {
        Ok(msg) => {
            record_invite(&msg.id)?;
            let v = with_attachments(db, std::slice::from_ref(&msg))?;
            Ok(json_resp(
                201,
                json!({ "message": v.as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null) }),
            ))
        }
        Err(e) => {
            // Record the failed attempt so nothing silently vanishes.
            let mut failed: Option<Message> = None;
            if let Ok(f) = insert_tracked(
                db,
                NewMessage {
                    conversation_id: conv_id.to_string(),
                    channel: channel.to_string(),
                    direction: "out".to_string(),
                    body: str_or_empty(&b, "body"),
                    subject: str_or_empty(&b, "subject"),
                    status: "failed".to_string(),
                    ..Default::default()
                },
            ) {
                if !send_files.is_empty() {
                    let _ = save_message_attachments(state, &f.id, &send_files);
                }
                let _ = record_invite(&f.id);
                failed = Some(f);
            }
            let (status, message) = at_err_parts(&e);
            match failed {
                Some(f) => {
                    let v = with_attachments(db, std::slice::from_ref(&f))?;
                    Ok(json_resp(
                        status,
                        json!({
                            "error": message,
                            "failed_message": v.as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null),
                        }),
                    ))
                }
                None => Ok(err_resp(status, &message)),
            }
        }
    }
}

fn conversation_read(state: &AppState, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    db.mark_read(conv_id)?;
    Ok(json_resp(200, json!({ "ok": true })))
}

fn conversation_seed_email(state: &AppState, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let settings = settings(state);
    let Some(conv) = db.get_conversation(conv_id)? else {
        return Ok(err_resp(404, "not found"));
    };
    let seeded = |v: bool, reason: Option<&str>| -> Response {
        match reason {
            Some(r) => json_resp(200, json!({ "seeded": v, "reason": r })),
            None => json_resp(200, json!({ "seeded": v })),
        }
    };
    if conv.is_group != 0 {
        return Ok(seeded(false, Some("group")));
    }
    if !db.list_messages(conv_id, 1, None)?.is_empty() {
        return Ok(seeded(false, Some("not-empty")));
    }
    let members = db.conversation_members(conv_id)?;
    let Some(contact) = members.first().filter(|c| !c.email.is_empty()) else {
        return Ok(seeded(false, Some("no-email")));
    };
    if !settings.imap_ready() {
        return Ok(seeded(false, Some("imap-not-configured")));
    }
    let found = latest_email_with(&ImapConfig::from_settings(&settings), &contact.email, 1500);
    match found {
        Ok(Some(found)) if !found.body.is_empty() => {
            let ext_id = if found.mailbox == "inbox" {
                format!("mail:{}", found.uid)
            } else {
                format!("sentmail:{}", found.uid)
            };
            match db.has_external_id(&ext_id) {
                Ok(true) => Ok(seeded(false, Some("already-present"))),
                Ok(false) => {
                    match insert_tracked(
                        db,
                        NewMessage {
                            conversation_id: conv_id.to_string(),
                            channel: "email".to_string(),
                            direction: found.direction.clone(),
                            body: found.body.clone(),
                            subject: found.subject.clone(),
                            external_id: ext_id,
                            message_id: Some(found.message_id.clone()),
                            created_at: Some(found.date.clone()),
                            ..Default::default()
                        },
                    ) {
                        Ok(_) => Ok(seeded(true, None)),
                        Err(_) => Ok(seeded(false, Some("lookup-failed"))),
                    }
                }
                Err(_) => Ok(seeded(false, Some("lookup-failed"))),
            }
        }
        Ok(_) => Ok(seeded(false, Some("none-found"))),
        Err(_) => Ok(seeded(false, Some("lookup-failed"))),
    }
}

// ---------- appointments / diary / calendar routes (unit 10) ----------

/// Shared 404 gate for the appointment sub-routes: conversation must
/// exist, the appointment must belong to it and not be 'removed'.
fn appointment_gate(
    state: &AppState,
    conv_id: &str,
    appt_id: &str,
) -> ApiResult<Option<crate::db::Appointment>> {
    let db = db(state)?;
    if db.get_conversation(conv_id)?.is_none() {
        return Ok(None);
    }
    match db.get_appointment(appt_id)? {
        Some(a) if a.conversation_id == conv_id && a.status != "removed" => Ok(Some(a)),
        _ => Ok(None),
    }
}

fn appt_value(a: &Option<crate::db::Appointment>) -> Value {
    a.as_ref()
        .map(|x| serde_json::to_value(x).unwrap_or(Value::Null))
        .unwrap_or(Value::Null)
}

fn appointments_get(state: &AppState, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    if db.get_conversation(conv_id)?.is_none() {
        return Ok(err_resp(404, "not found"));
    }
    Ok(json_resp(
        200,
        json!({ "appointments": db.list_appointments(conv_id)? }),
    ))
}

fn appointments_post(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    if db.get_conversation(conv_id)?.is_none() {
        return Ok(err_resp(404, "not found"));
    }
    // Personal diary entry (no email invitation): same appointments
    // store the diary side panel reads. (The TS try/catch around
    // readBody is dead — readBody itself never throws.)
    let b = read_body(req);
    let title = js_trim(&str_or_empty(&b, "title")).to_string();
    let starts_raw = str_or_empty(&b, "starts_at");
    let ends_raw = str_or_empty(&b, "ends_at");
    let starts_ms = crate::tz::parse_iso_millis(&starts_raw);
    let ends_ms = crate::tz::parse_iso_millis(&ends_raw);
    if title.is_empty() {
        return Ok(err_resp(400, "Give the entry a title."));
    }
    let (Some(starts_ms), Some(ends_ms)) = (starts_ms, ends_ms) else {
        return Ok(err_resp(400, "Pick a start and end time."));
    };
    if starts_raw.is_empty() || ends_raw.is_empty() {
        return Ok(err_resp(400, "Pick a start and end time."));
    }
    if ends_ms <= starts_ms {
        return Ok(err_resp(
            400,
            "The end time has to be after the start time.",
        ));
    }
    let appt = db.insert_appointment(NewAppointment {
        conversation_id: conv_id.to_string(),
        message_id: Some(str_or_empty(&b, "message_id")),
        title,
        starts_at: crate::db::iso_from_millis(starts_ms),
        ends_at: crate::db::iso_from_millis(ends_ms),
        location: Some(str_or_empty(&b, "location")),
        description: Some(str_or_empty(&b, "description")),
        status: Some("planned".to_string()),
        ..Default::default()
    })?;
    Ok(json_resp(
        201,
        json!({ "appointment": serde_json::to_value(&appt).unwrap_or(Value::Null) }),
    ))
}

fn calendar_sync(state: &AppState) -> ApiResult<Response> {
    // Manual sync only: fetch the feed, parse it server-side, and return
    // a preview. Nothing is written until POST /api/calendar/import.
    let db = db(state)?;
    let feed_url = js_string_or_empty(settings(state).get("calendar", "feedUrl"));
    if feed_url.is_empty() {
        return Ok(err_resp(
            400,
            "Set your calendar feed URL in Settings first.",
        ));
    }
    let text = match fetch_ical_feed(&feed_url) {
        Ok(t) => t,
        Err(e) => {
            return Ok(err_resp(
                502,
                if e.is_empty() {
                    "Couldn't fetch the calendar feed."
                } else {
                    &e
                },
            ))
        }
    };
    let events = match preview_from_feed_text(db, &text) {
        Ok(ev) => ev,
        Err(e) => {
            return Ok(err_resp(
                400,
                if e.is_empty() {
                    "Couldn't parse the calendar feed."
                } else {
                    &e
                },
            ))
        }
    };
    let fetched_at = crate::db::now_iso();
    {
        let mut s = crate::write_lock(&state.settings);
        s.set("calendar", "lastSyncAt", json!(fetched_at));
        s.save(&state.config_path())?;
    }
    Ok(json_resp(
        200,
        json!({ "events": events, "fetched_at": fetched_at }),
    ))
}

fn calendar_import(state: &AppState, req: &Request) -> ApiResult<Response> {
    // Confirm step of the calendar sync: write the checked preview rows
    // as diary entries. Dedupe by uid::start so re-syncs never duplicate.
    let db = db(state)?;
    let b = read_body(req);
    let items: Vec<Value> = match field(&b, "items") {
        Some(Value::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if items.is_empty() {
        return Ok(err_resp(400, "Nothing selected to import."));
    }
    let mut results: Vec<Value> = Vec::new();
    let (mut imported, mut skipped) = (0i64, 0i64);
    for it in &items {
        let key = str_or_empty(it, "key");
        let summary = js_trim(&str_or_empty(it, "summary")).to_string();
        let start = str_or_empty(it, "start");
        let end = str_or_empty(it, "end");
        let conv_id = str_or_empty(it, "conversation_id");
        let starts_ms = crate::tz::parse_iso_millis(&start);
        let ends_ms = crate::tz::parse_iso_millis(&end);
        let conv = if conv_id.is_empty() {
            None
        } else {
            db.get_conversation(&conv_id)?
        };
        let mut skip = |results: &mut Vec<Value>, status: &str, reason: &str| {
            skipped += 1;
            results.push(json!({ "key": key, "status": status, "reason": reason }));
        };
        if js_truthy(field(it, "cancelled")) {
            skip(&mut results, "cancelled", "Event was cancelled.");
            continue;
        }
        let (Some(starts_ms), Some(ends_ms)) = (starts_ms, ends_ms) else {
            skip(&mut results, "invalid", "Missing or invalid event details.");
            continue;
        };
        if key.is_empty()
            || summary.is_empty()
            || start.is_empty()
            || end.is_empty()
            || ends_ms <= starts_ms
        {
            skip(&mut results, "invalid", "Missing or invalid event details.");
            continue;
        }
        let Some(conv) = conv else {
            skip(
                &mut results,
                "no_conversation",
                "No conversation for the matched contact.",
            );
            continue;
        };
        if db.get_appointment_by_uid(&key)?.is_some() {
            skip(&mut results, "already_imported", "Already imported.");
            continue;
        }
        db.insert_appointment(NewAppointment {
            conversation_id: conv.id.clone(),
            uid: Some(key.clone()),
            title: js_slice(&summary, 200),
            starts_at: crate::db::iso_from_millis(starts_ms),
            ends_at: crate::db::iso_from_millis(ends_ms),
            location: Some(js_slice(&str_or_empty(it, "location"), 300)),
            description: Some(js_slice(&str_or_empty(it, "description"), 2000)),
            organizer: Some(js_slice(&str_or_empty(it, "organizer"), 200)),
            status: Some("planned".to_string()),
            ..Default::default()
        })?;
        imported += 1;
        results.push(json!({
            "key": key,
            "status": "imported",
            "conversation_id": conv.id,
            "conversation_name": conv.name,
        }));
    }
    Ok(json_resp(
        200,
        json!({ "results": results, "imported": imported, "skipped": skipped }),
    ))
}

fn appointment_status(
    state: &AppState,
    req: &Request,
    conv_id: &str,
    appt_id: &str,
) -> ApiResult<Response> {
    let db = db(state)?;
    if appointment_gate(state, conv_id, appt_id)?.is_none() {
        return Ok(err_resp(404, "not found"));
    }
    let b = read_body(req);
    let status = str_or_empty(&b, "status");
    if !["accepted", "declined", "cancelled"].contains(&status.as_str()) {
        return Ok(err_resp(400, "Pick accepted, declined, or cancelled."));
    }
    let updated = db.set_appointment_status(appt_id, &status)?;
    Ok(json_resp(
        200,
        json!({ "appointment": appt_value(&updated) }),
    ))
}

fn appointment_delete(state: &AppState, conv_id: &str, appt_id: &str) -> ApiResult<Response> {
    // Remove an unresponded invitation. Answered invites are history —
    // the route 404s on anything that isn't pending.
    let db = db(state)?;
    let Some(appt) = appointment_gate(state, conv_id, appt_id)? else {
        return Ok(err_resp(404, "not found"));
    };
    if appt.status != "sent" && appt.status != "received" {
        return Ok(err_resp(404, "not found"));
    }
    let removed = db.remove_appointment(appt_id)?;
    Ok(json_resp(
        200,
        json!({ "appointment": appt_value(&removed), "removed": true }),
    ))
}

fn appointment_rsvp(
    state: &AppState,
    req: &Request,
    conv_id: &str,
    appt_id: &str,
) -> ApiResult<Response> {
    // RSVP to an invitation: updates the diary and, when the invitation
    // names an organizer, emails them a real METHOD:REPLY .ics.
    let db = db(state)?;
    let settings = settings(state);
    let Some(appt) = appointment_gate(state, conv_id, appt_id)? else {
        return Ok(err_resp(404, "not found"));
    };
    let b = read_body(req);
    let response = str_or_empty(&b, "response");
    if !["accepted", "declined"].contains(&response.as_str()) {
        return Ok(err_resp(400, "Pick accepted or declined."));
    }
    let updated = db.set_appointment_status(appt_id, &response)?;
    let organizer = js_trim(&appt.organizer).to_string();
    let self_addr = js_trim(settings.string("smtp", "from")).to_lowercase();
    // Nobody to reply to (or we'd be replying to ourselves): local
    // diary update only.
    if organizer.is_empty() || organizer.to_lowercase() == self_addr {
        return Ok(json_resp(
            200,
            json!({ "appointment": appt_value(&updated), "message": Value::Null, "rsvp": false }),
        ));
    }
    let partstat = if response == "accepted" {
        "ACCEPTED"
    } else {
        "DECLINED"
    };
    let verb = if response == "accepted" {
        "Accepted"
    } else {
        "Declined"
    };
    let starts_ms = crate::tz::parse_iso_millis(&appt.starts_at).unwrap_or(0);
    let ends_ms = crate::tz::parse_iso_millis(&appt.ends_at).unwrap_or(0);
    let ics = build_ics(&BuildIcsOpts {
        uid: if appt.uid.is_empty() {
            new_event_uid()
        } else {
            appt.uid.clone()
        },
        summary: appt.title.clone(),
        starts_at: starts_ms,
        ends_at: ends_ms,
        location: if appt.location.is_empty() {
            None
        } else {
            Some(appt.location.clone())
        },
        organizer: Some(organizer.clone()),
        attendees: vec![(
            settings.string("smtp", "from").to_string(),
            Some(partstat.to_string()),
        )],
        method: Some("REPLY".to_string()),
        ..Default::default()
    });
    let mid = new_message_id();
    let text = format!("{verb}: {}", appt.title);
    let sent = send_mail(
        &SmtpConfig::from_settings(&settings),
        &SendMailOpts {
            to: vec![organizer],
            subject: text.clone(),
            text: text.clone(),
            in_reply_to: None,
            message_id: Some(mid.clone()),
            attachments: vec![MailAttachment {
                filename: "reply.ics".to_string(),
                mime: "text/calendar".to_string(),
                data: ics.into_bytes(),
            }],
        },
    );
    if let Err(e) = sent {
        // The diary still records the user's decision; the reply just
        // didn't go out.
        return Ok(json_resp(
            200,
            json!({
                "appointment": appt_value(&updated),
                "message": Value::Null,
                "rsvp": false,
                "rsvp_error": e.message,
            }),
        ));
    }
    let msg = insert_tracked(
        db,
        NewMessage {
            conversation_id: conv_id.to_string(),
            channel: "email".to_string(),
            direction: "out".to_string(),
            body: text.clone(),
            subject: text,
            external_id: String::new(),
            message_id: Some(mid),
            status: "sent".to_string(),
            ..Default::default()
        },
    )?;
    let v = with_attachments(db, std::slice::from_ref(&msg))?;
    Ok(json_resp(
        200,
        json!({
            "appointment": appt_value(&updated),
            "message": v.as_array().and_then(|a| a.first().cloned()).unwrap_or(Value::Null),
            "rsvp": true,
        }),
    ))
}

// ---------- shared files / attachment download (unit 10) ----------

fn conversation_files(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    if db.get_conversation(conv_id)?.is_none() {
        return Ok(err_resp(404, "not found"));
    }
    // Math.min(Number(limit || 30), 100); non-integer/NaN binds as a
    // SQLite datatype mismatch in Bun (500), same as messages_get.
    let raw = req.query_param("limit").unwrap_or_default();
    let n = if raw.is_empty() {
        30.0
    } else {
        js_number(&Value::String(raw))
    };
    let limit = if n.is_nan() { n } else { n.min(100.0) };
    if !limit.is_finite() || limit.fract() != 0.0 {
        return plain("datatype mismatch");
    }
    let limit = limit as i64;
    let q = js_slice(js_trim(&req.query_param("q").unwrap_or_default()), 80);
    if !q.is_empty() {
        // Math.max(1, Math.min(365, Number(days) || 90)) — echoed
        // unfloored; the db search floors it (db.ts daysInt).
        let days_num = req
            .query_param("days")
            .map(|d| js_number(&Value::String(d)))
            .unwrap_or(0.0);
        let days_raw = if days_num == 0.0 || days_num.is_nan() {
            90.0
        } else {
            days_num
        };
        let days = days_raw.clamp(1.0, 365.0);
        let files = db.search_conversation_attachments(conv_id, &q, days.floor() as i64, limit)?;
        // JS prints integral numbers bare (90, not 90.0).
        let days_v = if days.fract() == 0.0 {
            json!(days as i64)
        } else {
            json!(days)
        };
        return Ok(json_resp(
            200,
            json!({ "files": files, "q": q, "days": days_v }),
        ));
    }
    Ok(json_resp(
        200,
        json!({ "files": db.list_conversation_attachments(conv_id, limit)? }),
    ))
}

fn attachment_download(state: &AppState, att_id: &str) -> ApiResult<Response> {
    // The id comes from the DB row, so there is no path traversal:
    // bytes are read from <data>/attachments/<id>.
    let db = db(state)?;
    let Some(att) = db.get_attachment(att_id)? else {
        return Ok(err_resp(404, "not found"));
    };
    let bytes = match fs::read(attachment_path(state, &att.id)) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(err_resp(404, "file missing"))
        }
        Err(e) => return Err(e.into()),
    };
    let safe_name: String = att
        .filename
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '"'))
        .collect();
    let mime = if att.mime.is_empty() {
        "application/octet-stream"
    } else {
        &att.mime
    };
    // Content-Length is the body's own length (write_response); the TS
    // sets it from att.size, identical unless the file was truncated
    // out from under the row.
    Ok(Response::new(200, mime, bytes)
        .header(
            "Content-Disposition",
            &format!("inline; filename=\"{safe_name}\""),
        )
        .header("Cache-Control", "private, max-age=86400"))
}

// ---------- relay feeds / settings / google / harvests (unit 11) ----------

/// `Math.max(0, Number(param || 0) || 0)` + the seconds/ms magnitude
/// check + `new Date(sinceMs).toISOString()` (RangeError past the JS
/// Date range). Returns the since ISO string.
fn feed_since_iso(req: &Request) -> ApiResult<String> {
    let raw = req.query_param("since").unwrap_or_default();
    let n = if raw.is_empty() {
        0.0
    } else {
        js_number(&Value::String(raw))
    };
    let since = if n == 0.0 || n.is_nan() {
        0.0
    } else {
        n.max(0.0)
    };
    let since_ms = if since > 0.0 && since < 1e12 {
        since * 1000.0
    } else {
        since
    };
    if !since_ms.is_finite() || since_ms > 8.64e15 {
        return plain("Invalid time value");
    }
    Ok(crate::db::iso_from_millis(since_ms.trunc() as i64))
}

/// `Math.min(200, Math.max(1, Number(param || 50) || 50))`; a
/// non-integer limit binds as a SQLite datatype mismatch in Bun.
fn feed_limit(req: &Request) -> ApiResult<i64> {
    let raw = req.query_param("limit").unwrap_or_default();
    let n = if raw.is_empty() {
        50.0
    } else {
        js_number(&Value::String(raw))
    };
    let n = if n == 0.0 || n.is_nan() { 50.0 } else { n };
    let limit = n.clamp(1.0, 200.0);
    if limit.fract() != 0.0 {
        return plain("datatype mismatch");
    }
    Ok(limit as i64)
}

/// `Math.floor(Date.parse(iso) / 1000) || 0`.
fn epoch_secs(iso: &str) -> i64 {
    match crate::tz::parse_iso_millis(iso) {
        Some(ms) => ms.div_euclid(1000),
        None => 0,
    }
}

/// GET /api/relay/emails — Switchboard incremental-sync feed.
fn relay_emails(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let since_iso = feed_since_iso(req)?;
    let limit = feed_limit(req)?;
    let settings = settings(state);
    let rows = db.list_email_messages(&since_iso, limit)?;
    let mut emails = Vec::new();
    for r in &rows {
        let parts: Vec<String> = serde_json::from_str::<Value>(if r.participants.is_empty() {
            "[]"
        } else {
            &r.participants
        })
        .ok()
        .and_then(|v| match v {
            Value::Array(items) => Some(
                items
                    .iter()
                    .filter_map(|i| i.as_str().map(str::to_string))
                    .collect(),
            ),
            _ => None,
        })
        .unwrap_or_default();
        let mut contacts = Vec::new();
        for id in &parts {
            if let Some(c) = db.get_contact(id)? {
                contacts.push(c);
            }
        }
        let (from, from_name, to) = if r.direction == "out" {
            let from = {
                let f = js_string_or_empty(settings.get("smtp", "from"));
                if f.is_empty() {
                    js_string_or_empty(settings.get("imap", "user"))
                } else {
                    f
                }
            };
            let to = contacts
                .iter()
                .map(|c| c.email.clone())
                .filter(|e| !e.is_empty())
                .collect::<Vec<_>>()
                .join(", ");
            (from, "me".to_string(), to)
        } else {
            let sender = contacts.first();
            (
                sender.map(|c| c.email.clone()).unwrap_or_default(),
                sender.map(|c| c.name.clone()).unwrap_or_default(),
                js_string_or_empty(settings.get("imap", "user")),
            )
        };
        emails.push(json!({
            "id": r.id,
            "from": from,
            "from_name": from_name,
            "to": to,
            "subject": r.subject,
            "snippet": js_slice(&r.body, 200),
            "date": epoch_secs(&r.created_at),
            "has_attachments": r.has_attachments > 0,
        }));
    }
    Ok(json_resp(200, json!({ "emails": emails })))
}

/// GET /api/relay/notes-emails — Abba notes ingest feed.
fn relay_notes_emails(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let since_iso = feed_since_iso(req)?;
    let limit = feed_limit(req)?;
    let rows = db.list_notes_mail(&since_iso, limit)?;
    let emails: Vec<Value> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "message_id": r.message_id,
                "subject": r.subject,
                "body": r.body,
                "from": r.from_addr,
                "date": epoch_secs(&r.date_iso),
            })
        })
        .collect();
    Ok(json_resp(200, json!({ "emails": emails })))
}

fn settings_get(state: &AppState) -> ApiResult<Response> {
    let s = settings(state);
    // Spread the section, drop the secret (pass/token: undefined in
    // the TS, which JSON.stringify omits), report presence only.
    let strip = |section: &str, secret: &str, has: &str| -> Value {
        let mut obj = s.section(section);
        obj.remove(secret);
        obj.insert(has.to_string(), json!(s.truthy(section, secret)));
        Value::Object(obj)
    };
    Ok(json_resp(
        200,
        json!({
            "smtp": strip("smtp", "pass", "hasPass"),
            "imap": strip("imap", "pass", "hasPass"),
            "matrix": strip("matrix", "token", "hasToken"),
            "google": {
                "clientId": s.get("google", "clientId").cloned().unwrap_or(Value::Null),
                "hasClientSecret": s.truthy("google", "clientSecret"),
                "connected": s.google_ready(),
                "email": s.get("google", "email").cloned().unwrap_or(Value::Null),
            },
            // The feed URL is a secret — clients only learn whether one is set.
            "calendar": {
                "configured": s.truthy("calendar", "feedUrl"),
                "lastSyncAt": s.get("calendar", "lastSyncAt").cloned().unwrap_or(Value::Null),
            },
        }),
    ))
}

fn settings_post(state: &AppState, req: &Request) -> ApiResult<Response> {
    let b = read_body(req);
    let section = field(&b, "section").and_then(Value::as_str).unwrap_or("");
    if !["smtp", "imap", "matrix", "google", "calendar"].contains(&section) {
        return Ok(err_resp(400, "unknown settings section"));
    }
    // const vals = b.values || {}; keep existing secrets on "__KEEP__".
    let mut vals = match field(&b, "values") {
        Some(v) if js_truthy(Some(v)) => v.clone(),
        _ => json!({}),
    };
    let keep_key = match section {
        "smtp" | "imap" => Some("pass"),
        "matrix" => Some("token"),
        "google" => Some("clientSecret"),
        "calendar" => Some("feedUrl"),
        _ => None,
    };
    if let (Some(key), Value::Object(obj)) = (keep_key, &mut vals) {
        if obj.get(key).and_then(Value::as_str) == Some("__KEEP__") {
            obj.remove(key);
        }
    }
    {
        let mut s = crate::write_lock(&state.settings);
        s.merge_section(section, &vals);
        s.save(&state.config_path())?;
    }
    if section == "imap" {
        // Harvests came from the old mailbox.
        *crate::lock(&state.sent_cache) = None;
        *crate::lock(&state.sms_cache) = None;
    }
    Ok(json_resp(200, json!({ "ok": true })))
}

/// A googleToken()/Google failure: plain Errors carry no status (the
/// TS atErr 500s them; the contacts route reads `.status`).
struct GoogleFail {
    status: Option<i64>,
    message: String,
}

impl From<crate::google::GoogleError> for GoogleFail {
    fn from(e: crate::google::GoogleError) -> GoogleFail {
        GoogleFail {
            status: Some(e.status),
            message: e.message,
        }
    }
}

/// `googleToken()`: a live access token, refreshing (and persisting)
/// when expired. Settings are re-read under the write lock after a
/// refresh so a concurrent settings POST is not clobbered.
fn google_token(state: &AppState) -> Result<String, GoogleFail> {
    let g = crate::google::GoogleSettings::from_settings(&settings(state));
    if g.client_id.is_empty() || g.client_secret.is_empty() {
        return Err(GoogleFail {
            status: None,
            message: "Add your Google OAuth client in Settings first.".to_string(),
        });
    }
    if g.refresh_token.is_empty() {
        return Err(GoogleFail {
            status: None,
            message: "Connect Google in Settings first.".to_string(),
        });
    }
    if !g.access_token.is_empty() && g.expires_at > crate::db::now_millis() as f64 + 60000.0 {
        return Ok(g.access_token);
    }
    let t = crate::google::refresh_access_token(&g.client_id, &g.client_secret, &g.refresh_token)?;
    let expires_at = crate::db::now_millis() as f64 + t.expires_in * 1000.0;
    {
        let mut s = crate::write_lock(&state.settings);
        s.set("google", "accessToken", json!(t.access_token));
        s.set("google", "expiresAt", json!(expires_at));
        s.save(&state.config_path()).map_err(|e| GoogleFail {
            status: None,
            message: e.to_string(),
        })?;
    }
    Ok(t.access_token)
}

fn settings_test(state: &AppState, req: &Request) -> ApiResult<Response> {
    let b = read_body(req);
    let service = field(&b, "service").and_then(Value::as_str).unwrap_or("");
    let s = settings(state);
    match service {
        "smtp" => {
            validate_smtp(&SmtpConfig::from_settings(&s))?;
            Ok(json_resp(200, json!({ "ok": true })))
        }
        "imap" => {
            validate_imap(&ImapConfig::from_settings(&s))?;
            Ok(json_resp(200, json!({ "ok": true })))
        }
        "matrix" => {
            let user_id = validate_matrix(&MatrixConfig::from_settings(&s))?;
            {
                let mut w = crate::write_lock(&state.settings);
                w.set("matrix", "userId", json!(user_id));
                w.save(&state.config_path())?;
            }
            Ok(json_resp(200, json!({ "ok": true, "userId": user_id })))
        }
        "google" => {
            // GoogleError is not an atErr case in the TS: 500 + message.
            let token = google_token(state).map_err(|e| ApiError::Plain(e.message))?;
            let email = crate::google::google_account_email(&token)
                .map_err(|e| ApiError::Plain(e.message))?;
            {
                let mut w = crate::write_lock(&state.settings);
                w.set("google", "email", json!(email));
                w.save(&state.config_path())?;
            }
            Ok(json_resp(200, json!({ "ok": true, "email": email })))
        }
        _ => Ok(err_resp(400, "unknown service")),
    }
}

fn matrix_rooms_get(state: &AppState) -> ApiResult<Response> {
    let rooms = matrix_rooms(&MatrixConfig::from_settings(&settings(state)))?;
    Ok(json_resp(200, json!({ "rooms": rooms })))
}

/// `${u.protocol}//${u.host}/api/google/callback` — the server is
/// plain HTTP, so the protocol is http: and the host is the Host
/// header Bun built req.url from.
fn google_redirect_uri(req: &Request) -> String {
    let host = req.header("host").unwrap_or("localhost");
    format!("http://{host}/api/google/callback")
}

fn google_auth_get(state: &AppState, req: &Request) -> ApiResult<Response> {
    let s = settings(state);
    let client_id = js_string_or_empty(s.get("google", "clientId"));
    if client_id.is_empty() {
        return Ok(err_resp(
            400,
            "Add your Google OAuth client ID in Settings first.",
        ));
    }
    Ok(json_resp(
        200,
        json!({ "url": crate::google::google_auth_url(&client_id, &google_redirect_uri(req)) }),
    ))
}

fn redirect(location: &str) -> Response {
    // new Response(null, { status: 302, headers: { Location } }) —
    // no Content-Type, empty body.
    Response {
        status: 302,
        headers: vec![("Location".to_string(), location.to_string())],
        body: Vec::new(),
    }
}

fn google_callback(state: &AppState, req: &Request) -> ApiResult<Response> {
    let code = req.query_param("code");
    let denied = req.query_param("error");
    if denied.as_deref().is_some_and(|d| !d.is_empty())
        || code.as_deref().is_none_or(|c| c.is_empty())
    {
        return Ok(redirect("/?google=denied#/settings"));
    }
    let code = code.unwrap_or_default();
    let g = crate::google::GoogleSettings::from_settings(&settings(state));
    let outcome = (|| -> Result<(), String> {
        let t = crate::google::exchange_code(
            &g.client_id,
            &g.client_secret,
            &code,
            &google_redirect_uri(req),
        )
        .map_err(|e| e.message)?;
        let email = crate::google::google_account_email(&t.access_token).unwrap_or_default();
        let mut w = crate::write_lock(&state.settings);
        w.set("google", "accessToken", json!(t.access_token));
        if let Some(refresh) = &t.refresh_token {
            w.set("google", "refreshToken", json!(refresh));
        }
        w.set(
            "google",
            "expiresAt",
            json!(crate::db::now_millis() as f64 + t.expires_in * 1000.0),
        );
        w.set("google", "email", json!(email));
        w.save(&state.config_path()).map_err(|e| e.to_string())?;
        Ok(())
    })();
    match outcome {
        Ok(()) => Ok(redirect("/?google=connected#/settings")),
        Err(_) => Ok(redirect("/?google=error#/settings")),
    }
}

fn google_contacts_get(state: &AppState) -> ApiResult<Response> {
    let outcome = google_token(state)
        .and_then(|token| crate::google::list_google_contacts(&token).map_err(GoogleFail::from));
    match outcome {
        Ok(contacts) => Ok(json_resp(200, json!({ "contacts": contacts }))),
        Err(e) => {
            let st = if e.status == Some(401) || e.status == Some(403) {
                401
            } else {
                502
            };
            Ok(json_resp(
                st,
                json!({ "error": e.message, "notConnected": st == 401 }),
            ))
        }
    }
}

/// `handleImportContacts`: picked contacts from Google / sent mail /
/// recent SMS, deduped by email, GV number, or name.
fn import_contacts(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let items: Vec<(String, String, String)> = match field(&b, "contacts") {
        Some(Value::Array(list)) => list
            .iter()
            .map(|c| {
                (
                    js_trim(&js_string_or_empty(field(c, "name"))).to_string(),
                    js_trim(&js_string_or_empty(field(c, "email"))).to_lowercase(),
                    norm_gv_digits(&js_string_or_empty(field(c, "gv_number"))),
                )
            })
            .filter(|(name, email, gv)| !name.is_empty() || !email.is_empty() || !gv.is_empty())
            .collect(),
        _ => Vec::new(),
    };
    let existing = db.list_contacts()?;
    let mut have_email: Vec<String> = existing
        .iter()
        .map(|c| c.email.to_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    let mut have_gv: Vec<String> = existing
        .iter()
        .map(|c| norm_gv_digits(&c.gv_number))
        .filter(|d| !d.is_empty())
        .collect();
    let mut have_name: Vec<String> = existing.iter().map(|c| c.name.to_lowercase()).collect();
    let (mut imported, mut skipped) = (0i64, 0i64);
    for (name, email, gv) in &items {
        if db.count_active_contacts()? >= MAX_PEOPLE {
            break;
        }
        if (!email.is_empty() && have_email.contains(email))
            || (!gv.is_empty() && have_gv.contains(gv))
            || have_name.contains(&name.to_lowercase())
        {
            skipped += 1;
            continue;
        }
        let display = if !name.is_empty() {
            name.clone()
        } else if !email.is_empty() {
            email.clone()
        } else {
            gv.clone()
        };
        let c = db.create_contact(NewContact {
            name: display.clone(),
            email: email.clone(),
            gv_number: gv.clone(),
            color: pick_color(&display).to_string(),
            ..Default::default()
        })?;
        db.dm_for(&c.id)?;
        if !email.is_empty() {
            have_email.push(email.clone());
        }
        if !gv.is_empty() {
            have_gv.push(gv.clone());
        }
        have_name.push(c.name.to_lowercase());
        imported += 1;
    }
    Ok(json_resp(
        200,
        json!({
            "imported": imported,
            "skipped": skipped,
            "capped": db.count_active_contacts()? >= MAX_PEOPLE,
        }),
    ))
}

fn google_disconnect(state: &AppState) -> ApiResult<Response> {
    let mut w = crate::write_lock(&state.settings);
    w.set("google", "accessToken", json!(""));
    w.set("google", "refreshToken", json!(""));
    w.set("google", "expiresAt", json!(0));
    w.set("google", "email", json!(""));
    w.save(&state.config_path())?;
    Ok(json_resp(200, json!({ "ok": true })))
}

fn recent_sms_get(state: &AppState) -> ApiResult<Response> {
    let db = db(state)?;
    let s = settings(state);
    if !s.imap_ready() {
        return Ok(err_resp(400, "Add your mail account in Settings first."));
    }
    let now = crate::db::now_millis();
    let fresh = {
        let cache = crate::lock(&state.sms_cache);
        cache
            .as_ref()
            .filter(|c| now - c.at_ms <= 5 * 60 * 1000)
            .cloned()
    };
    let cache = match fresh {
        Some(c) => c,
        None => match harvest_recent_sms(&ImapConfig::from_settings(&s), 14) {
            Ok(h) => {
                let c = crate::app::SmsCache {
                    at_ms: now,
                    conversations: h
                        .conversations
                        .iter()
                        .map(|c| crate::app::SmsConversation {
                            number: c.number.clone(),
                            name: c.name.clone(),
                            count: c.count,
                            last_date: c.last_date.clone(),
                            reply_to: c
                                .reply_to
                                .as_ref()
                                .map(|r| (r.message_id.clone(), r.from.clone(), r.subject.clone())),
                        })
                        .collect(),
                    scanned: h.scanned,
                };
                for conv in &h.conversations {
                    if let Some(r) = &conv.reply_to {
                        db.kv_set(
                            &format!("gv:reply:{}", conv.number),
                            &json!({
                                "messageId": r.message_id,
                                "from": r.from,
                                "subject": r.subject,
                            })
                            .to_string(),
                        )?;
                    }
                }
                *crate::lock(&state.sms_cache) = Some(c.clone());
                c
            }
            Err(e) => {
                *crate::lock(&state.sms_cache) = None;
                return Ok(err_resp(502, &e.message));
            }
        },
    };
    // Cross-reference with existing contacts by GV number (fresh
    // every request; first contact per number wins).
    let mut by_gv: Vec<(String, String, String)> = Vec::new();
    for c in db.list_contacts()? {
        let d = norm_gv_digits(&c.gv_number);
        if d.len() == 10 && !by_gv.iter().any(|(n, _, _)| *n == d) {
            by_gv.push((d, c.id.clone(), c.name.clone()));
        }
    }
    let conversations: Vec<Value> = cache
        .conversations
        .iter()
        .map(|c| {
            json!({
                "number": c.number,
                "name": c.name,
                "count": c.count,
                "lastDate": c.last_date,
                "replyTo": match &c.reply_to {
                    Some((mid, from, subject)) => json!({
                        "messageId": mid, "from": from, "subject": subject,
                    }),
                    None => Value::Null,
                },
                "contact": match by_gv.iter().find(|(n, _, _)| *n == c.number) {
                    Some((_, id, name)) => json!({ "id": id, "name": name }),
                    None => Value::Null,
                },
            })
        })
        .collect();
    Ok(json_resp(
        200,
        json!({ "conversations": conversations, "scanned": cache.scanned }),
    ))
}

fn sent_contacts_get(state: &AppState) -> ApiResult<Response> {
    let s = settings(state);
    if !s.imap_ready() {
        return Ok(err_resp(400, "Add your mail account in Settings first."));
    }
    let now = crate::db::now_millis();
    let fresh = {
        let cache = crate::lock(&state.sent_cache);
        cache
            .as_ref()
            .filter(|c| now - c.at_ms <= 5 * 60 * 1000)
            .cloned()
    };
    let cache = match fresh {
        Some(c) => c,
        None => {
            let self_emails: Vec<String> = [
                js_string_or_empty(s.get("imap", "user")),
                js_string_or_empty(s.get("smtp", "from")),
            ]
            .into_iter()
            .filter(|e| !e.is_empty())
            .collect();
            match harvest_sent_contacts(&ImapConfig::from_settings(&s), 40, &self_emails) {
                Ok(contacts) => {
                    let c = crate::app::SentCache {
                        at_ms: now,
                        contacts: contacts
                            .into_iter()
                            .map(|c| (c.name, c.email, c.count))
                            .collect(),
                    };
                    *crate::lock(&state.sent_cache) = Some(c.clone());
                    c
                }
                Err(e) => {
                    *crate::lock(&state.sent_cache) = None;
                    return Ok(err_resp(502, &e.message));
                }
            }
        }
    };
    let contacts: Vec<Value> = cache
        .contacts
        .iter()
        .map(|(name, email, count)| json!({ "name": name, "email": email, "count": count }))
        .collect();
    Ok(json_resp(200, json!({ "contacts": contacts })))
}

// ---------- commitments / decisions / suggestions / nudges (unit 11) ----------

fn q_param(req: &Request) -> String {
    js_slice(js_trim(&req.query_param("q").unwrap_or_default()), 80)
}

fn suggestions_get(state: &AppState, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    if db.get_conversation(conv_id)?.is_none() {
        return Ok(err_resp(404, "not found"));
    }
    let suggestions = list_suggestions(db, conv_id).map_err(ApiError::Plain)?;
    Ok(json_resp(200, json!({ "suggestions": suggestions })))
}

fn suggestion_action(
    state: &AppState,
    req: &Request,
    sid: &str,
    action: &str,
) -> ApiResult<Response> {
    let db = db(state)?;
    let outcome = if action == "dismiss" {
        dismiss_suggestion(db, sid).map(|()| None)
    } else {
        let b = read_body(req);
        let text_field = |key: &str| -> Option<String> {
            field(&b, key).and_then(Value::as_str).map(str::to_string)
        };
        confirm_suggestion(
            db,
            sid,
            &ConfirmOpts {
                text: text_field("text"),
                owner: text_field("owner"),
                due_date: text_field("due_date"),
                due_time: text_field("due_time"),
                participants: match field(&b, "participants") {
                    Some(Value::Array(items)) => Some(items.iter().map(js_string).collect()),
                    _ => None,
                },
                decided_at: text_field("decided_at"),
            },
        )
        .map(Some)
    };
    match outcome {
        Ok(None) => Ok(json_resp(200, json!({ "ok": true }))),
        Ok(Some(rec)) => Ok(json_resp(
            201,
            json!({ "ok": true, "record": serde_json::to_value(rec).unwrap_or(Value::Null) }),
        )),
        Err(e) => {
            let status = if e.contains("not found") { 404 } else { 400 };
            Ok(err_resp(status, &e))
        }
    }
}

fn nudge_action(state: &AppState, req: &Request, key: &str, action: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let outcome = if action == "snooze" {
        let b = read_body(req);
        let days = field(&b, "days").map(js_number).unwrap_or(f64::NAN);
        snooze_nudge(db, key, days)
    } else {
        dismiss_nudge(db, key)
    };
    match outcome {
        Ok(row) => Ok(json_resp(
            200,
            json!({ "ok": true, "state": serde_json::to_value(row).unwrap_or(Value::Null) }),
        )),
        Err(e) => {
            let status = if e == "not found" { 404 } else { 400 };
            Ok(err_resp(status, &e))
        }
    }
}

fn export_response(body: Vec<u8>, content_type: &str, filename: &str) -> Response {
    Response::new(200, content_type, body).header(
        "Content-Disposition",
        &format!("attachment; filename=\"{filename}\""),
    )
}

fn commitments_export(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let format = req.query_param("format").unwrap_or_default();
    if format == "csv" {
        let csv = export_csv(db, "commitments").map_err(ApiError::Plain)?;
        return Ok(export_response(
            csv.into_bytes(),
            "text/csv",
            "relay-commitments.csv",
        ));
    }
    let exported = export_json(db).map_err(ApiError::Plain)?;
    let text = serde_json::to_string_pretty(&exported).unwrap_or_else(|_| "{}".to_string());
    Ok(export_response(
        text.into_bytes(),
        "application/json",
        "relay-commitments.json",
    ))
}

fn decisions_export(state: &AppState, req: &Request) -> ApiResult<Response> {
    let db = db(state)?;
    let format = req.query_param("format").unwrap_or_default();
    if format == "csv" {
        let csv = export_csv(db, "decisions").map_err(ApiError::Plain)?;
        return Ok(export_response(
            csv.into_bytes(),
            "text/csv",
            "relay-decisions.csv",
        ));
    }
    let exported = export_json(db).map_err(ApiError::Plain)?;
    let text = serde_json::to_string_pretty(&json!({
        "exported_at": crate::db::now_iso(),
        "decisions": exported.decisions,
    }))
    .unwrap_or_else(|_| "{}".to_string());
    Ok(export_response(
        text.into_bytes(),
        "application/json",
        "relay-decisions.json",
    ))
}

fn commitment_nudge(state: &AppState, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    match record_nudge(db, id).map_err(ApiError::Plain)? {
        Some(rec) => Ok(json_resp(
            200,
            json!({ "commitment": serde_json::to_value(rec).unwrap_or(Value::Null) }),
        )),
        None => Ok(err_resp(404, "not found")),
    }
}

fn commitment_patch(state: &AppState, req: &Request, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let patch_field = |key: &str| -> Option<String> {
        if has_field(&b, key) {
            Some(
                field(&b, key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        } else {
            None
        }
    };
    let patch = CommitmentPatch {
        text: patch_field("text"),
        owner: patch_field("owner"),
        due_date: patch_field("due_date"),
        due_time: patch_field("due_time"),
        status: patch_field("status"),
    };
    match patch_commitment(db, id, &patch) {
        Ok(Some(rec)) => Ok(json_resp(
            200,
            json!({ "commitment": serde_json::to_value(rec).unwrap_or(Value::Null) }),
        )),
        Ok(None) => Ok(err_resp(404, "not found")),
        Err(e) => Ok(err_resp(400, &e)),
    }
}

fn decision_patch(state: &AppState, req: &Request, id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let patch = DecisionPatch {
        text: if has_field(&b, "text") {
            Some(str_nullish(&b, "text"))
        } else {
            None
        },
        participants: match field(&b, "participants") {
            Some(Value::Array(items)) if has_field(&b, "participants") => {
                Some(items.iter().map(js_string).collect())
            }
            _ => None,
        },
        decided_at: if has_field(&b, "decided_at") {
            Some(str_nullish(&b, "decided_at"))
        } else {
            None
        },
    };
    match patch_decision(db, id, &patch) {
        Ok(Some(rec)) => Ok(json_resp(
            200,
            json!({ "decision": serde_json::to_value(rec).unwrap_or(Value::Null) }),
        )),
        Ok(None) => Ok(err_resp(404, "not found")),
        Err(e) => Ok(err_resp(400, &e)),
    }
}

fn conv_commitments_get(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let status = req.query_param("status").unwrap_or_default();
    let commitments =
        list_commitments(db, conv_id, &q_param(req), &status).map_err(ApiError::Plain)?;
    Ok(json_resp(200, json!({ "commitments": commitments })))
}

fn conv_commitments_post(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let text_field = |key: &str| -> Option<String> {
        field(&b, key).and_then(Value::as_str).map(str::to_string)
    };
    let outcome = create_commitment(
        db,
        &NewCommitment {
            conversation_id: conv_id.to_string(),
            message_id: Some(text_field("message_id").unwrap_or_default()),
            text: str_or_empty(&b, "text"),
            owner: Some(text_field("owner").unwrap_or_else(|| "me".to_string())),
            due_date: Some(text_field("due_date").unwrap_or_default()),
            due_time: Some(text_field("due_time").unwrap_or_default()),
            source: Some("manual".to_string()),
        },
    );
    match outcome {
        Ok(rec) => {
            // Manual marking teaches the loop (best-effort).
            let _ = teach_from_manual(db, &rec.text, "commitment", conv_id);
            Ok(json_resp(
                201,
                json!({ "commitment": serde_json::to_value(rec).unwrap_or(Value::Null) }),
            ))
        }
        Err(e) => Ok(err_resp(400, &e)),
    }
}

fn conv_decisions_get(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let decisions = list_decisions(db, conv_id, &q_param(req)).map_err(ApiError::Plain)?;
    Ok(json_resp(200, json!({ "decisions": decisions })))
}

fn conv_decisions_post(state: &AppState, req: &Request, conv_id: &str) -> ApiResult<Response> {
    let db = db(state)?;
    let b = read_body(req);
    let text_field = |key: &str| -> Option<String> {
        field(&b, key).and_then(Value::as_str).map(str::to_string)
    };
    let outcome = create_decision(
        db,
        &NewDecision {
            conversation_id: conv_id.to_string(),
            message_id: Some(text_field("message_id").unwrap_or_default()),
            text: str_or_empty(&b, "text"),
            participants: match field(&b, "participants") {
                Some(Value::Array(items)) => Some(items.iter().map(js_string).collect()),
                _ => None,
            },
            decided_at: text_field("decided_at"),
            source: Some("manual".to_string()),
        },
    );
    match outcome {
        Ok(rec) => {
            let _ = teach_from_manual(db, &rec.text, "decision", conv_id);
            Ok(json_resp(
                201,
                json!({ "decision": serde_json::to_value(rec).unwrap_or(Value::Null) }),
            ))
        }
        Err(e) => Ok(err_resp(400, &e)),
    }
}

// ---------- poll loops (unit 11) ----------

/// `ingestCalendarAttachments`: record one appointment per .ics event
/// on a message (deduped by UID).
fn ingest_calendar_attachments(
    state: &AppState,
    message_id: &str,
    conv_id: &str,
    direction: &str,
) -> ApiResult<()> {
    let db = db(state)?;
    let atts: Vec<_> = db
        .list_attachments_for_messages(&[message_id.to_string()])?
        .into_iter()
        .filter(|a| a.mime == "text/calendar" || a.filename.to_lowercase().ends_with(".ics"))
        .collect();
    for a in atts {
        let Ok(bytes) = fs::read(attachment_path(state, &a.id)) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for ev in parse_ics(&text) {
            if ev.uid.is_empty() || db.get_appointment_by_uid(&ev.uid)?.is_some() {
                continue;
            }
            db.insert_appointment(NewAppointment {
                conversation_id: conv_id.to_string(),
                message_id: Some(message_id.to_string()),
                uid: Some(ev.uid),
                title: ev.summary,
                starts_at: ev.dtstart,
                ends_at: ev.dtend,
                location: Some(ev.location),
                description: Some(ev.description),
                organizer: Some(ev.organizer),
                status: Some(
                    if direction == "in" {
                        "received"
                    } else {
                        "sent"
                    }
                    .to_string(),
                ),
            })?;
        }
    }
    Ok(())
}

/// `conversationForContacts`: the DM for one contact, else the group
/// whose members match exactly — created on the spot (capped) unless
/// `create` is false, which reports None for a would-be new group.
fn conversation_for_contacts(
    db: &Db,
    ids: &[String],
    create: bool,
) -> ApiResult<Option<Conversation>> {
    let mut unique: Vec<String> = Vec::new();
    for id in ids {
        if !unique.contains(id) {
            unique.push(id.clone());
        }
    }
    if unique.len() == 1 {
        return Ok(Some(db.dm_for(&unique[0])?));
    }
    let mut want = unique.clone();
    want.sort();
    let want = want.join(",");
    for item in db.list_conversations(true)? {
        let conv = item.conversation;
        if conv.is_group == 0 {
            continue;
        }
        let mut have: Vec<String> = db
            .conversation_members(&conv.id)?
            .into_iter()
            .map(|m| m.id)
            .collect();
        have.sort();
        if have.join(",") == want {
            return Ok(Some(conv));
        }
    }
    if !create {
        return Ok(None);
    }
    // No matching group yet: create it, capped at the group size
    // limit so a huge thread never drops the mail entirely.
    let capped = &unique[..unique.len().min((MAX_PEOPLE - 1) as usize)];
    let mut members = Vec::new();
    for id in capped {
        if let Some(c) = db.get_contact(id)? {
            members.push(c);
        }
    }
    if members.len() < 2 {
        return Ok(Some(db.dm_for(&unique[0])?));
    }
    let name = if members.len() == 2 {
        format!("{} & {}", members[0].name, members[1].name)
    } else {
        members
            .iter()
            .map(|m| m.name.clone())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let member_ids: Vec<String> = members.iter().map(|m| m.id.clone()).collect();
    Ok(Some(db.create_group(&name, &member_ids, "")?))
}

/// `selfEmailSet`: our own addresses, never thread participants.
fn self_email_set(s: &Settings) -> Vec<String> {
    [
        js_string_or_empty(s.get("imap", "user")),
        js_string_or_empty(s.get("smtp", "from")),
    ]
    .into_iter()
    .filter(|e| !e.is_empty())
    .map(|e| e.to_lowercase())
    .collect()
}

/// `participantContactIds`: tracked contacts on an inbound email
/// (sender + to/cc), excluding ourselves, in first-seen order.
fn participant_contact_ids(
    s: &Settings,
    m: &UnseenMail,
    by_email: &[(String, Contact)],
) -> Vec<String> {
    let self_set = self_email_set(s);
    let mut ids: Vec<String> = Vec::new();
    for raw in std::iter::once(&m.from).chain(m.to.iter()) {
        let email = extract_email(raw);
        if email.is_empty() || self_set.contains(&email) {
            continue;
        }
        if let Some((_, c)) = by_email.iter().find(|(e, _)| *e == email) {
            if !ids.contains(&c.id) {
                ids.push(c.id.clone());
            }
        }
    }
    ids
}

fn by_email_map(contacts: &[Contact]) -> Vec<(String, Contact)> {
    // Map construction: a later contact with the same email wins.
    let mut out: Vec<(String, Contact)> = Vec::new();
    for c in contacts.iter().filter(|c| !c.email.is_empty()) {
        let key = c.email.to_lowercase();
        if let Some(slot) = out.iter_mut().find(|(e, _)| *e == key) {
            slot.1 = c.clone();
        } else {
            out.push((key, c.clone()));
        }
    }
    out
}

fn mail_attachments_to_mail(files: &[crate::imap::InboundAttachment]) -> Vec<MailAttachment> {
    files
        .iter()
        .map(|f| MailAttachment {
            filename: f.filename.clone(),
            mime: f.mime.clone(),
            data: f.data.clone(),
        })
        .collect()
}

/// `pollMail`: sweeps, unseen INBOX import (email/SMS/missed-call/
/// Greenroom), inbound attachments + .ics ingest, sent-mail sync,
/// suggestion sweep. Errors land in lastPoll.mailError, never throw.
pub fn poll_mail(state: &AppState) {
    let Some(db) = state.db.as_deref() else {
        return;
    };
    // Silent 24h auto-drop for unresponded invites + Greenroom expiry;
    // both run regardless of mail configuration.
    let _ = db.sweep_stale_appointments(None);
    let _ = db.sweep_staged_contacts(crate::db::now_millis());
    let s = settings(state);
    if !s.imap_ready() {
        return;
    }
    match poll_mail_inner(state, db, &s, &ImapConfig::from_settings(&s)) {
        Ok(()) => {
            let mut last = crate::lock(&state.last_poll);
            last.mail = Some(crate::db::now_iso());
            last.mail_error = None;
            drop(last);
            // Sent-mail sync + suggestion sweep ride the same cadence;
            // failures are logged, never break the poll.
            if let Err(e) = poll_sent_mail(state, db, &ImapConfig::from_settings(&s)) {
                eprintln!("sent-mail poll failed: {}", message_of(&e));
            }
            if let Err(e) = sweep_expired_suggestions(db) {
                eprintln!("suggestion sweep failed: {e}");
            }
        }
        Err(e) => {
            crate::lock(&state.last_poll).mail_error = Some(message_of(&e));
        }
    }
}

fn poll_mail_inner(state: &AppState, db: &Db, s: &Settings, cfg: &ImapConfig) -> ApiResult<()> {
    let mails = fetch_unseen(cfg, 50, "INBOX", 4000)?;
    let contacts = db.list_contacts()?;
    let by_email = by_email_map(&contacts);
    // byGv: later contacts win the Map slot, like byEmail.
    let mut by_gv: Vec<(String, Contact)> = Vec::new();
    for c in &contacts {
        let d = norm_gv_digits(&c.gv_number);
        if d.len() != 10 {
            continue;
        }
        if let Some(slot) = by_gv.iter_mut().find(|(n, _)| *n == d) {
            slot.1 = c.clone();
        } else {
            by_gv.push((d, c.clone()));
        }
    }
    let mut inbound_files: Vec<(String, String, String)> = Vec::new();
    for m in &mails {
        let ext_id = format!("mail:{}", m.uid);
        if db.has_external_id(&ext_id)? {
            continue;
        }
        // Google Voice missed-call alerts become a 📞 message in the
        // caller's conversation instead of an email thread.
        if let Some(missed) = parse_missed_call(&m.from, &m.subject, &m.body) {
            let caller = by_gv
                .iter()
                .find(|(d, _)| *d == missed.digits)
                .map(|(_, c)| c.clone());
            let conv_id = match caller {
                Some(caller) => db.dm_for(&caller.id)?.id,
                None => {
                    // Greenroom: a missed call from a staged number
                    // still counts as a reply.
                    let Some(st) = db.find_staged_by_gv(&missed.digits)? else {
                        continue; // not from someone we track
                    };
                    db.mark_staged_replied(&st.id)?;
                    db.staged_dm_for(&st.id)?.id
                }
            };
            insert_tracked(
                db,
                NewMessage {
                    conversation_id: conv_id,
                    channel: "sms".to_string(),
                    direction: "in".to_string(),
                    body: format!("📞 Missed call from {}", missed.name),
                    external_id: ext_id,
                    message_id: Some(m.message_id.clone()),
                    ..Default::default()
                },
            )?;
            continue;
        }
        let gv_num = gv_number_from(&m.from, &m.subject, &m.return_path);
        let contact: Option<Contact>;
        let mut channel = "email";
        let mut body = m.body.clone();
        let mut subject = m.subject.clone();
        if !gv_num.is_empty() {
            if !m.message_id.is_empty() && !m.from.is_empty() {
                db.kv_set(
                    &format!("gv:reply:{gv_num}"),
                    &json!({
                        "messageId": m.message_id,
                        "from": m.from,
                        "subject": m.subject,
                    })
                    .to_string(),
                )?;
            }
            contact = by_gv
                .iter()
                .find(|(d, _)| *d == gv_num)
                .map(|(_, c)| c.clone());
            channel = "sms";
            subject = String::new();
            body = strip_gv_footer(&body);
            if body.is_empty() {
                body = "(empty SMS)".to_string();
            }
        } else {
            // TS also resolves the sender contact here; the email
            // branch routes by participant ids instead.
            contact = None;
            body = strip_email_quotes(&body);
        }
        // Email threads live in exactly one conversation: several
        // tracked contacts (sender + to/cc) go to their group.
        let conv = if channel == "sms" {
            match contact {
                Some(c) => db.dm_for(&c.id)?,
                None => {
                    let Some(st) = db.find_staged_by_gv(&gv_num)? else {
                        continue; // not from someone we track
                    };
                    db.mark_staged_replied(&st.id)?;
                    db.staged_dm_for(&st.id)?
                }
            }
        } else {
            let ids = participant_contact_ids(s, m, &by_email);
            if ids.is_empty() {
                let Some(st) = db.find_staged_by_email(&extract_email(&m.from))? else {
                    continue; // nobody we track
                };
                db.mark_staged_replied(&st.id)?;
                db.staged_dm_for(&st.id)?
            } else {
                conversation_for_contacts(db, &ids, true)?
                    .expect("create=true always yields a conversation")
            }
        };
        let msg = insert_tracked(
            db,
            NewMessage {
                conversation_id: conv.id.clone(),
                channel: channel.to_string(),
                direction: "in".to_string(),
                body,
                subject,
                external_id: ext_id,
                message_id: Some(m.message_id.clone()),
                ..Default::default()
            },
        )?;
        // Inbound email attachments ride along (GV forwards are SMS).
        if channel == "email" {
            inbound_files.push((m.uid.clone(), msg.id, conv.id));
        }
    }
    if !inbound_files.is_empty() {
        let uids: Vec<String> = inbound_files.iter().map(|(u, _, _)| u.clone()).collect();
        match fetch_mail_attachments(cfg, &uids, "INBOX") {
            Ok(att_map) => {
                for (uid, message_id, conv_id) in &inbound_files {
                    let files = att_map
                        .iter()
                        .find(|(u, _)| u == uid)
                        .map(|(_, f)| f.as_slice())
                        .unwrap_or(&[]);
                    // Idempotent: a reprocessed message never duplicates files.
                    if !files.is_empty()
                        && db
                            .list_attachments_for_messages(std::slice::from_ref(message_id))?
                            .is_empty()
                    {
                        if let Err(e) = save_message_attachments(
                            state,
                            message_id,
                            &mail_attachments_to_mail(files),
                        ) {
                            eprintln!("inbound attachment fetch failed: {}", message_of(&e));
                            break;
                        }
                    }
                    if let Err(e) = ingest_calendar_attachments(state, message_id, conv_id, "in") {
                        eprintln!("inbound attachment fetch failed: {}", message_of(&e));
                        break;
                    }
                }
            }
            Err(e) => {
                eprintln!("inbound attachment fetch failed: {}", e.message);
            }
        }
    }
    Ok(())
}

/// `pollNotesFolder`: harvest the IMAP notes folder into notes_mail
/// for Abba. A missing folder / unconfigured IMAP skips quietly.
pub fn poll_notes_folder(state: &AppState) {
    let Some(db) = state.db.as_deref() else {
        return;
    };
    let s = settings(state);
    if !s.imap_ready() {
        return;
    }
    let folder = {
        let f = js_string_or_empty(s.get("imap", "notes_folder"));
        let f = if f.is_empty() { "Notes".to_string() } else { f };
        let f = js_trim(&f).to_string();
        if f.is_empty() {
            "Notes".to_string()
        } else {
            f
        }
    };
    poll_notes_folder_inner(db, &ImapConfig::from_settings(&s), &folder);
}

fn poll_notes_folder_inner(db: &Db, cfg: &ImapConfig, folder: &str) {
    let Ok(mails) = fetch_unseen(cfg, 50, folder, 8000) else {
        return; // folder missing, server hiccup — next interval
    };
    for m in &mails {
        match db.has_notes_mail_uid(&m.uid) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(_) => continue,
        }
        let body = {
            let b = strip_email_quotes(&m.body);
            if b.is_empty() {
                "(empty note)".to_string()
            } else {
                b
            }
        };
        let date_iso = match crate::tz::parse_iso_millis(&m.date_time) {
            Some(ms) if !m.date_time.is_empty() => crate::db::iso_from_millis(ms),
            _ => crate::db::now_iso(),
        };
        let _ = db.insert_notes_mail(
            &m.uid,
            Some(&m.message_id),
            Some(if m.subject.is_empty() {
                "(no subject)"
            } else {
                &m.subject
            }),
            Some(&body),
            Some(&m.from),
            &date_iso,
        );
    }
}

/// `normSubject`: lowercase, strip one Re:/Fwd: prefix, trim.
fn norm_subject(s: &str) -> String {
    let lower = s.to_lowercase();
    for prefix in ["re:", "fwd:", "fw:"] {
        if let Some(rest) = lower.strip_prefix(prefix) {
            return js_trim(rest).to_string();
        }
    }
    js_trim(&lower).to_string()
}

/// `findSentDuplicate`: a Relay-composed outbound email stored before
/// Message-IDs were recorded, matched fuzzily (conversation, subject,
/// ±15 minutes, attachment filename set).
fn find_sent_duplicate(
    db: &Db,
    conv_id: &str,
    subject: &str,
    date_iso: &str,
    filenames: &[String],
) -> ApiResult<Option<Message>> {
    let Some(t) = crate::tz::parse_iso_millis(date_iso) else {
        return Ok(None);
    };
    let want_subj = norm_subject(subject);
    let mut want_files = filenames.to_vec();
    want_files.sort();
    let want_files = want_files.join("\0");
    let cands: Vec<Message> = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, conversation_id, channel, direction, body, subject, \
                    external_id, message_id, participants, status, created_at \
             FROM messages WHERE conversation_id = ? AND direction = 'out' \
               AND channel = 'email' AND (message_id IS NULL OR message_id = '') \
             ORDER BY created_at DESC LIMIT 200",
        )?;
        let rows = stmt.query_map(rusqlite::params![conv_id], |row| {
            Ok(Message {
                id: row.get(0)?,
                conversation_id: row.get(1)?,
                channel: row.get(2)?,
                direction: row.get(3)?,
                body: row.get(4)?,
                subject: row.get(5)?,
                external_id: row.get(6)?,
                message_id: row.get(7)?,
                participants: row.get(8)?,
                status: row.get(9)?,
                created_at: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })?;
    for c in cands {
        let Some(ct) = crate::tz::parse_iso_millis(&c.created_at) else {
            continue;
        };
        if (ct - t).abs() > 15 * 60_000 {
            continue;
        }
        if norm_subject(&c.subject) != want_subj {
            continue;
        }
        let mut have_files: Vec<String> = db
            .list_attachments_for_messages(std::slice::from_ref(&c.id))?
            .into_iter()
            .map(|a| a.filename)
            .collect();
        have_files.sort();
        if have_files.join("\0") != want_files {
            continue;
        }
        return Ok(Some(c));
    }
    Ok(None)
}

fn import_sent_item(
    state: &AppState,
    db: &Db,
    cfg: &ImapConfig,
    mailbox: &str,
    item: &SentMailItem,
    by_email: &[(String, Contact)],
    self_emails: &[String],
) -> ApiResult<()> {
    // Exact dedupe: already imported, or composed inside Relay.
    if !item.message_id.is_empty() {
        let exists: bool = db.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT 1 FROM messages WHERE message_id = ? LIMIT 1",
                    rusqlite::params![item.message_id],
                    |_| Ok(()),
                )
                .map(|()| true)
                .unwrap_or(false))
        })?;
        if exists {
            return Ok(());
        }
    }
    let ext_id = format!("sentmail:{mailbox}:{}", item.uid);
    if db.has_external_id(&ext_id)? {
        return Ok(());
    }
    let mut seen: Vec<String> = Vec::new();
    let mut recipients: Vec<Contact> = Vec::new();
    for raw in &item.to {
        let email = extract_email(raw);
        if email.is_empty() || self_emails.contains(&email) || seen.contains(&email) {
            continue;
        }
        seen.push(email.clone());
        if !parse_gv_number(&email).is_empty() {
            continue; // SMS sends are already recorded by the composer
        }
        if let Some((_, c)) = by_email.iter().find(|(e, _)| *e == email) {
            recipients.push(c.clone());
        }
    }
    if recipients.is_empty() {
        return Ok(()); // nobody we track
    }
    let recipient_ids: Vec<String> = recipients.iter().map(|c| c.id.clone()).collect();
    let conv = conversation_for_contacts(db, &recipient_ids, true)?
        .expect("create=true always yields a conversation");
    // Attachments first, so the fuzzy duplicate check can compare
    // filename sets.
    let mut files: Vec<crate::imap::InboundAttachment> = Vec::new();
    match fetch_mail_attachments(cfg, std::slice::from_ref(&item.uid), mailbox) {
        Ok(att_map) => {
            if let Some((_, f)) = att_map.iter().find(|(u, _)| *u == item.uid) {
                files = f.clone();
            }
        }
        Err(e) => {
            eprintln!("sent-mail attachment fetch failed: {}", e.message);
        }
    }
    let filenames: Vec<String> = files.iter().map(|f| f.filename.clone()).collect();
    if let Some(dup) = find_sent_duplicate(db, &conv.id, &item.subject, &item.date, &filenames)? {
        // Backfill the Message-ID so future polls match exactly.
        if !item.message_id.is_empty() {
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE messages SET message_id = ? WHERE id = ?",
                    rusqlite::params![item.message_id, dup.id],
                )?;
                Ok(())
            })?;
        }
        return Ok(());
    }
    let msg = insert_tracked(
        db,
        NewMessage {
            conversation_id: conv.id.clone(),
            channel: "email".to_string(),
            direction: "out".to_string(),
            body: if item.body.is_empty() {
                "(no text)".to_string()
            } else {
                item.body.clone()
            },
            subject: item.subject.clone(),
            external_id: ext_id,
            message_id: Some(item.message_id.clone()),
            status: "sent".to_string(),
            created_at: if item.date.is_empty() {
                None
            } else {
                Some(item.date.clone())
            },
            ..Default::default()
        },
    )?;
    if !files.is_empty() {
        save_message_attachments(state, &msg.id, &mail_attachments_to_mail(&files))?;
    }
    // Invitations sent from a regular mail app land in the diary too.
    ingest_calendar_attachments(state, &msg.id, &conv.id, "out")?;
    Ok(())
}

/// `pollSentMail`: import mail sent from outside Relay, watermarked
/// by UID per mailbox; first run backfills 90 days (newest 200).
fn poll_sent_mail(state: &AppState, db: &Db, cfg: &ImapConfig) -> ApiResult<()> {
    let prev_box = db.kv_get("imap:sent:box")?;
    let resume_uid: Option<i64> = if prev_box.is_empty() {
        None
    } else {
        let raw = db.kv_get("imap:sent:lastuid")?;
        let n = js_number(&Value::String(if raw.is_empty() {
            String::new()
        } else {
            raw
        }));
        // Number(kvGet(...) || "") — "" is 0, finite; garbage is NaN.
        if n.is_finite() {
            Some(n.trunc() as i64)
        } else {
            None
        }
    };
    let result = fetch_sent_mail(
        cfg,
        if prev_box.is_empty() {
            None
        } else {
            resume_uid
        },
        90,
        200,
    )?;
    let Some(mailbox) = result.mailbox else {
        return Ok(()); // no Sent folder found
    };
    if !result.items.is_empty() {
        let contacts = db.list_contacts()?;
        let by_email = by_email_map(&contacts);
        let self_emails = self_email_set(&settings(state));
        for item in &result.items {
            if let Err(e) =
                import_sent_item(state, db, cfg, &mailbox, item, &by_email, &self_emails)
            {
                eprintln!(
                    "sent-mail import failed for uid {} {}",
                    item.uid,
                    message_of(&e)
                );
            }
        }
    }
    db.kv_set("imap:sent:box", &mailbox)?;
    if let Some(max_uid) = result.max_uid {
        db.kv_set("imap:sent:lastuid", &max_uid.to_string())?;
    }
    Ok(())
}

/// `pollMatrixOnce`: /sync long-poll; the first sync only records the
/// batch token (history is not imported).
pub fn poll_matrix_once(state: &AppState) {
    let Some(db) = state.db.as_deref() else {
        return;
    };
    let s = settings(state);
    if !s.matrix_ready() {
        return;
    }
    let outcome = (|| -> ApiResult<()> {
        let since = db.kv_get("matrix_since")?;
        let first = since.is_empty();
        let result = matrix_sync(
            &MatrixConfig::from_settings(&s),
            if since.is_empty() {
                None
            } else {
                Some(since.as_str())
            },
            20000,
        )?;
        if !result.next_batch.is_empty() {
            db.kv_set("matrix_since", &result.next_batch)?;
        }
        if !first {
            let contacts = db.list_contacts()?;
            // room -> conversation; group rooms overwrite DM rooms.
            let mut room_to_conv: Vec<(String, String)> = Vec::new();
            for c in &contacts {
                if !c.matrix_room_id.is_empty() {
                    let conv_id = db.dm_for(&c.id)?.id;
                    if let Some(slot) = room_to_conv
                        .iter_mut()
                        .find(|(r, _)| *r == c.matrix_room_id)
                    {
                        slot.1 = conv_id;
                    } else {
                        room_to_conv.push((c.matrix_room_id.clone(), conv_id));
                    }
                }
            }
            for item in db.list_conversations(true)? {
                let conv = item.conversation;
                if conv.is_group != 0 && !conv.matrix_room_id.is_empty() {
                    if let Some(slot) = room_to_conv
                        .iter_mut()
                        .find(|(r, _)| *r == conv.matrix_room_id)
                    {
                        slot.1 = conv.id.clone();
                    } else {
                        room_to_conv.push((conv.matrix_room_id.clone(), conv.id.clone()));
                    }
                }
            }
            for m in &result.messages {
                let ext_id = format!("matrix:{}", m.event_id);
                if m.event_id.is_empty() || db.has_external_id(&ext_id)? {
                    continue;
                }
                let Some((_, conv_id)) = room_to_conv.iter().find(|(r, _)| *r == m.room_id) else {
                    continue; // room we don't track
                };
                insert_tracked(
                    db,
                    NewMessage {
                        conversation_id: conv_id.clone(),
                        channel: "matrix".to_string(),
                        direction: "in".to_string(),
                        body: m.body.clone(),
                        external_id: ext_id,
                        created_at: Some(crate::db::iso_from_millis(m.ts.trunc() as i64)),
                        ..Default::default()
                    },
                )?;
            }
        }
        Ok(())
    })();
    let mut last = crate::lock(&state.last_poll);
    match outcome {
        Ok(()) => {
            last.matrix = Some(crate::db::now_iso());
            last.matrix_error = None;
        }
        Err(e) => {
            last.matrix_error = Some(message_of(&e));
        }
    }
}

/// `startPollers`: IMAP every 60s (first after 5s), notes every 5min
/// (first after 30s), Matrix long-poll loop with a 2s breather.
/// Threads are detached like the TS timers; each poll is internally
/// error-swallowing (lastPoll / quiet skip), as in the TS.
pub fn start_pollers(state: std::sync::Arc<AppState>) {
    // Each iteration is panic-guarded: a panicking poll must not kill
    // its thread and silently stop that channel until restart (the TS
    // setInterval loops survive a throwing tick the same way).
    fn guarded(name: &str, f: impl FnOnce()) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err() {
            eprintln!("relay: {name} poll panicked; continuing");
        }
    }
    {
        let state = std::sync::Arc::clone(&state);
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            guarded("mail", || poll_mail(&state));
            std::thread::sleep(std::time::Duration::from_secs(55));
        });
    }
    {
        let state = std::sync::Arc::clone(&state);
        std::thread::spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(30));
            guarded("notes", || poll_notes_folder(&state));
            std::thread::sleep(std::time::Duration::from_secs(5 * 60 - 30));
        });
    }
    std::thread::spawn(move || loop {
        guarded("matrix", || poll_matrix_once(&state));
        std::thread::sleep(std::time::Duration::from_secs(2));
    });
}

/// The boot-time repair sweeps from the top of server.ts (after
/// openDb + bootSettings, before serving): GV-footer scrub, truncated
/// body / Message-ID repair over IMAP, quote-strip sweep. All
/// idempotent; the IMAP repair blocks startup exactly like the TS
/// top-level await does.
pub fn boot_sweeps(state: &AppState) {
    let Some(db) = state.db.as_deref() else {
        return;
    };
    // Scrub GV footer boilerplate out of stored inbound SMS bodies.
    if let Ok(rows) = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, body FROM messages WHERE channel = 'sms' AND direction = 'in' \
             AND (body LIKE '%To respond to this text message%' \
                  OR body LIKE '%YOUR ACCOUNT <https://voice.google.com>%')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }) {
        let mut scrubbed = 0;
        for (id, body) in rows {
            let clean = strip_gv_footer(&body);
            if clean != body {
                let clean = if clean.is_empty() {
                    "(empty SMS)".to_string()
                } else {
                    clean
                };
                if db
                    .with_conn(|conn| {
                        conn.execute(
                            "UPDATE messages SET body = ? WHERE id = ?",
                            rusqlite::params![clean, id],
                        )?;
                        Ok(())
                    })
                    .is_ok()
                {
                    scrubbed += 1;
                }
            }
        }
        if scrubbed > 0 {
            println!("scrubbed GV footers from {scrubbed} stored SMS message(s)");
        }
    }
    // Re-fetch full bodies for inbound mail/SMS stored truncated at
    // the old 280-char snippet cap; backfill Message-IDs.
    let s = settings(state);
    if s.imap_ready() {
        let cfg = ImapConfig::from_settings(&s);
        if let Ok(rows) = db.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, external_id, channel, message_id, LENGTH(body) AS len \
                 FROM messages WHERE direction = 'in' AND channel IN ('email', 'sms') \
                   AND external_id LIKE 'mail:%' \
                   AND (LENGTH(body) = 280 OR message_id = '')",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }) {
            let mut repaired = 0;
            for (id, external_id, channel, message_id, len) in rows {
                let uid = external_id.strip_prefix("mail:").unwrap_or("");
                if uid.is_empty() || !uid.bytes().all(|b| b.is_ascii_digit()) {
                    continue;
                }
                let mut new_body: Option<String> = None;
                let mut new_mid: Option<String> = None;
                let mut failed = false;
                if len == 280 {
                    match fetch_inbox_body(&cfg, uid, 4000) {
                        Ok(full) => {
                            let full = if channel == "sms" {
                                strip_gv_footer(&full)
                            } else {
                                full
                            };
                            // JS .length counts UTF-16 units.
                            if full.encode_utf16().count() > 280 {
                                new_body = Some(full);
                            }
                        }
                        Err(_) => failed = true,
                    }
                }
                if !failed && message_id.is_empty() {
                    match fetch_inbox_message_id(&cfg, uid) {
                        Ok(mid) => {
                            if !mid.is_empty() {
                                new_mid = Some(mid);
                            }
                        }
                        Err(_) => failed = true,
                    }
                }
                if failed {
                    continue; // stale UID — leave the row alone
                }
                if new_body.is_some() || new_mid.is_some() {
                    if db
                        .with_conn(|conn| {
                            conn.execute(
                                "UPDATE messages SET body = COALESCE(?, body), \
                                        message_id = COALESCE(?, message_id) WHERE id = ?",
                                rusqlite::params![new_body, new_mid, id],
                            )?;
                            Ok(())
                        })
                        .is_ok()
                    {
                        repaired += 1;
                    }
                }
            }
            if repaired > 0 {
                println!("repaired {repaired} truncated email/SMS message(s)");
            }
        }
    }
    // Strip quoted reply history + signatures from stored inbound mail.
    if let Ok(rows) = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, body FROM messages WHERE channel = 'email' AND direction = 'in' \
             AND (body LIKE '% wrote:%' OR body LIKE '%' || char(10) || '>%' \
                  OR body LIKE '%' || char(10) || '-- %')",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }) {
        let checked = rows.len();
        let mut stripped = 0;
        for (id, body) in rows {
            let clean = strip_email_quotes(&body);
            if clean != body
                && db
                    .with_conn(|conn| {
                        conn.execute(
                            "UPDATE messages SET body = ? WHERE id = ?",
                            rusqlite::params![clean, id],
                        )?;
                        Ok(())
                    })
                    .is_ok()
            {
                stripped += 1;
            }
        }
        if stripped > 0 {
            println!("stripped quoted history from {stripped} stored email message(s)");
        } else if checked > 0 {
            println!("quote-strip sweep: {checked} stored email(s) checked, none needed stripping");
        }
    }
}

/// `migrateMessageParticipants`: backfill participant ids from server
/// envelopes, then re-thread multi-contact mail into its group.
/// Idempotent; dry-run writes nothing and previews would-be groups.
fn migrate_message_participants(
    state: &AppState,
    dry_run: bool,
    cfg: &ImapConfig,
) -> ApiResult<Value> {
    let db = db(state)?;
    let s = settings(state);
    let (mut enriched, mut moved, mut unresolved) = (0i64, 0i64, 0i64);
    let mut groups: Vec<Value> = Vec::new();
    let mut seen_groups: Vec<String> = Vec::new();
    let mut note_group = |groups: &mut Vec<Value>, id: &str, name: &str| {
        let key = if id.is_empty() { name } else { id };
        if seen_groups.iter().any(|k| k == key) {
            return;
        }
        seen_groups.push(key.to_string());
        groups.push(json!({ "id": id, "name": name }));
    };
    // Dry-run only: message id -> participant ids phase 1 would write.
    let mut pending: Vec<(String, Vec<String>)> = Vec::new();

    // Phase 1 — backfill from the envelope on the server.
    let stale: Vec<(String, String)> = db.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT id, message_id FROM messages WHERE channel = 'email' \
               AND (participants = '' OR participants = '[]') AND message_id != ''",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })?;
    let scanned = stale.len() as i64;
    if !stale.is_empty() && s.imap_ready() {
        let message_ids: Vec<String> = stale.iter().map(|(_, mid)| mid.clone()).collect();
        let envelopes = lookup_envelopes_by_message_id(cfg, &message_ids)?;
        let contacts = db.list_contacts()?;
        let by_email = by_email_map(&contacts);
        let self_set = self_email_set(&s);
        for (id, message_id) in &stale {
            let ids: Vec<String> = match envelopes.iter().find(|(mid, _)| mid == message_id) {
                Some((_, env)) => {
                    let mut ids: Vec<String> = Vec::new();
                    for raw in std::iter::once(&env.from).chain(env.to.iter()) {
                        let email = extract_email(raw).to_lowercase();
                        if email.is_empty() || self_set.contains(&email) {
                            continue;
                        }
                        if let Some((_, c)) = by_email.iter().find(|(e, _)| *e == email) {
                            if !ids.contains(&c.id) {
                                ids.push(c.id.clone());
                            }
                        }
                    }
                    ids
                }
                None => Vec::new(),
            };
            if ids.is_empty() {
                unresolved += 1;
                continue;
            }
            if dry_run {
                pending.push((id.clone(), ids));
            } else {
                let json_ids = serde_json::to_string(&ids).unwrap_or_else(|_| "[]".to_string());
                db.with_conn(|conn| {
                    conn.execute(
                        "UPDATE messages SET participants = ? WHERE id = ?",
                        rusqlite::params![json_ids, id],
                    )?;
                    Ok(())
                })?;
            }
            enriched += 1;
        }
    } else {
        unresolved = scanned;
    }

    // Phase 2 — re-thread multi-participant mail sitting in a DM.
    let rows: Vec<(String, String, String)> = db.with_conn(|conn| {
        let sql = if dry_run {
            "SELECT id, conversation_id, participants FROM messages \
             WHERE channel = 'email' \
               AND (participants NOT IN ('', '[]') OR message_id != '')"
        } else {
            "SELECT id, conversation_id, participants FROM messages \
             WHERE channel = 'email' AND participants NOT IN ('', '[]')"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    })?;
    for (id, conversation_id, participants) in &rows {
        let mut ids: Vec<String> = serde_json::from_str::<Value>(participants)
            .ok()
            .and_then(|v| match v {
                Value::Array(items) => Some(
                    items
                        .iter()
                        .filter_map(|i| i.as_str().map(str::to_string))
                        .collect(),
                ),
                _ => None,
            })
            .unwrap_or_default();
        if ids.is_empty() && dry_run {
            if let Some((_, p)) = pending.iter().find(|(mid, _)| mid == id) {
                ids = p.clone();
            }
        }
        if ids.len() < 2 {
            continue;
        }
        let Some(conv) = db.get_conversation(conversation_id)? else {
            continue;
        };
        if conv.is_group != 0 {
            continue;
        }
        let target = conversation_for_contacts(db, &ids, !dry_run)?;
        if !dry_run {
            let Some(target) = target else { continue };
            if target.id == *conversation_id {
                continue;
            }
            db.with_conn(|conn| {
                conn.execute(
                    "UPDATE messages SET conversation_id = ? WHERE id = ?",
                    rusqlite::params![target.id, id],
                )?;
                Ok(())
            })?;
            note_group(&mut groups, &target.id, &target.name);
            moved += 1;
        } else if let Some(target) = target {
            if target.id != *conversation_id {
                note_group(&mut groups, &target.id, &target.name);
                moved += 1;
            }
        } else {
            // Would create a new group; preview it under its would-be name.
            let mut members = Vec::new();
            for cid in &ids {
                if let Some(c) = db.get_contact(cid)? {
                    members.push(c);
                }
            }
            if members.len() < 2 {
                continue;
            }
            let name = if members.len() == 2 {
                format!("{} & {}", members[0].name, members[1].name)
            } else {
                members
                    .iter()
                    .map(|m| m.name.clone())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            note_group(&mut groups, "new", &format!("{name} (new)"));
            moved += 1;
        }
    }
    Ok(json!({
        "scanned": scanned,
        "enriched": enriched,
        "moved": moved,
        "unresolved": unresolved,
        "groups": groups,
    }))
}

fn poll_post(state: &AppState) -> ApiResult<Response> {
    // Promise.all([pollMail(), pollMatrixOnce()]) — concurrent in the
    // TS; the Matrix long-poll (20s) must not serialize behind mail.
    std::thread::scope(|scope| {
        let mail = scope.spawn(|| poll_mail(state));
        let matrix = scope.spawn(|| poll_matrix_once(state));
        let _ = mail.join();
        let _ = matrix.join();
    });
    let last = crate::lock(&state.last_poll).clone();
    Ok(json_resp(
        200,
        json!({
            "ok": true,
            "lastPoll": serde_json::to_value(last).unwrap_or(Value::Null),
        }),
    ))
}

fn migrate_participants_post(state: &AppState, req: &Request) -> ApiResult<Response> {
    let b = read_body(req);
    let dry_run = js_truthy(field(&b, "dry_run"));
    let stats =
        migrate_message_participants(state, dry_run, &ImapConfig::from_settings(&settings(state)))?;
    let mut out = json!({ "ok": true, "dry_run": dry_run });
    if let (Value::Object(o), Value::Object(stats)) = (&mut out, stats) {
        o.extend(stats);
    }
    Ok(json_resp(200, out))
}

// ---------- dispatch ----------

/// Routes I dispatch, in TS order. `None` = no route matched; the
/// caller falls through to static/SPA/404 exactly like the TS.
pub fn handle_api(state: &AppState, req: &Request) -> Option<Response> {
    match route(state, req) {
        Ok(resp) => resp,
        Err(e) => Some(at_err(e)),
    }
}

fn route(state: &AppState, req: &Request) -> ApiResult<Option<Response>> {
    let path = req.path.as_str();
    let method = req.method.as_str();
    // ["", "api", ...] segments; captures are [^/]+ like the TS regexes.
    let seg: Vec<&str> = path.split('/').collect();
    let cap = |i: usize| -> Option<&str> { seg.get(i).copied().filter(|s| !s.is_empty()) };

    // ----- relay feeds / settings / google / harvests (TS order,
    // before contacts) -----
    if path == "/api/relay/emails" && method == "GET" {
        return relay_emails(state, req).map(Some);
    }
    if path == "/api/relay/notes-emails" && method == "GET" {
        return relay_notes_emails(state, req).map(Some);
    }
    if path == "/api/settings" && method == "GET" {
        return settings_get(state).map(Some);
    }
    if path == "/api/settings" && method == "POST" {
        return settings_post(state, req).map(Some);
    }
    if path == "/api/settings/test" && method == "POST" {
        return settings_test(state, req).map(Some);
    }
    if path == "/api/matrix/rooms" && method == "GET" {
        return matrix_rooms_get(state).map(Some);
    }
    if path == "/api/google/redirect-uri" && method == "GET" {
        return Ok(Some(json_resp(
            200,
            json!({ "redirect_uri": google_redirect_uri(req) }),
        )));
    }
    if path == "/api/google/auth" && method == "GET" {
        return google_auth_get(state, req).map(Some);
    }
    if path == "/api/google/callback" && method == "GET" {
        return google_callback(state, req).map(Some);
    }
    if path == "/api/google/contacts" && method == "GET" {
        return google_contacts_get(state).map(Some);
    }
    if (path == "/api/import-contacts" || path == "/api/google/import") && method == "POST" {
        return import_contacts(state, req).map(Some);
    }
    if path == "/api/google/disconnect" && method == "POST" {
        return google_disconnect(state).map(Some);
    }
    if path == "/api/recent-sms" && method == "GET" {
        return recent_sms_get(state).map(Some);
    }
    if path == "/api/sent-contacts" && method == "GET" {
        return sent_contacts_get(state).map(Some);
    }

    // ----- contacts -----
    if path == "/api/contacts" && method == "GET" {
        return contacts_get(state).map(Some);
    }
    if path == "/api/contacts" && method == "POST" {
        return contacts_post(state, req).map(Some);
    }
    if seg.len() == 4 && seg[1] == "api" && seg[2] == "contacts" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            match method {
                "GET" => return contact_get(state, &id).map(Some),
                "PATCH" => return contact_patch(state, req, &id).map(Some),
                "DELETE" => return contact_delete(state, &id).map(Some),
                _ => {}
            }
        }
    }

    // ----- greenroom (staged contacts) -----
    if path == "/api/staged" && method == "GET" {
        return staged_get(state).map(Some);
    }
    if path == "/api/staged" && method == "POST" {
        return staged_post(state, req).map(Some);
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "staged"
        && method == "GET"
        && seg[4] == "draft"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return staged_draft_get(state, &id).map(Some);
        }
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "staged"
        && method == "POST"
        && seg[4] == "promote"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return staged_promote(state, req, &id).map(Some);
        }
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "staged"
        && method == "POST"
        && ["release", "extend", "restage"].contains(&seg[4])
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return staged_action(state, &id, seg[4]).map(Some);
        }
    }

    // ----- conversations -----
    if path == "/api/conversations" && method == "GET" {
        return conversations_get(state, req).map(Some);
    }
    if path == "/api/conversations" && method == "POST" {
        return conversations_post(state, req).map(Some);
    }
    if seg.len() == 4 && seg[1] == "api" && seg[2] == "conversations" {
        if let Some(raw_id) = cap(3) {
            // The TS looks the conversation up before method dispatch:
            // a missing one 404s for every method.
            let id = decode_uri_component(raw_id)?;
            let db = db(state)?;
            let Some(conv) = db.get_conversation(&id)? else {
                return Ok(Some(err_resp(404, "not found")));
            };
            match method {
                "GET" => return conversation_get(state, &conv).map(Some),
                "PATCH" => return conversation_patch(state, req, &conv).map(Some),
                "DELETE" => return conversation_delete(state, &id).map(Some),
                _ => {}
            }
        }
    }
    // Retry a failed outbound message.
    if seg.len() == 7
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "messages"
        && seg[6] == "retry"
        && method == "POST"
    {
        if let (Some(raw_id), Some(raw_mid)) = (cap(3), cap(5)) {
            let id = decode_uri_component(raw_id)?;
            let mid = decode_uri_component(raw_mid)?;
            return message_retry(state, &id, &mid).map(Some);
        }
    }
    if seg.len() == 5 && seg[1] == "api" && seg[2] == "conversations" && seg[4] == "messages" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            let db = db(state)?;
            if db.get_conversation(&id)?.is_none() {
                return Ok(Some(err_resp(404, "not found")));
            }
            match method {
                "GET" => return messages_get(state, req, &id).map(Some),
                "POST" => return messages_post(state, req, &id).map(Some),
                _ => {}
            }
        }
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "read"
        && method == "POST"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return conversation_read(state, &id).map(Some);
        }
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "seed-email"
        && method == "POST"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return conversation_seed_email(state, &id).map(Some);
        }
    }

    // ----- appointments / diary -----
    if seg.len() == 5 && seg[1] == "api" && seg[2] == "conversations" && seg[4] == "appointments" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            match method {
                "GET" => return appointments_get(state, &id).map(Some),
                "POST" => return appointments_post(state, req, &id).map(Some),
                _ => {}
            }
        }
    }

    // ----- calendar feed (iCal secret address) sync -----
    if path == "/api/calendar/sync" && method == "POST" {
        return calendar_sync(state).map(Some);
    }
    if path == "/api/calendar/import" && method == "POST" {
        return calendar_import(state, req).map(Some);
    }

    // Accept / decline / cancel, remove, RSVP an appointment.
    if seg.len() == 7
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "appointments"
        && seg[6] == "status"
        && method == "POST"
    {
        if let (Some(raw_id), Some(raw_aid)) = (cap(3), cap(5)) {
            let id = decode_uri_component(raw_id)?;
            let aid = decode_uri_component(raw_aid)?;
            return appointment_status(state, req, &id, &aid).map(Some);
        }
    }
    if seg.len() == 6
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "appointments"
        && method == "DELETE"
    {
        if let (Some(raw_id), Some(raw_aid)) = (cap(3), cap(5)) {
            let id = decode_uri_component(raw_id)?;
            let aid = decode_uri_component(raw_aid)?;
            return appointment_delete(state, &id, &aid).map(Some);
        }
    }
    if seg.len() == 7
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "appointments"
        && seg[6] == "rsvp"
        && method == "POST"
    {
        if let (Some(raw_id), Some(raw_aid)) = (cap(3), cap(5)) {
            let id = decode_uri_component(raw_id)?;
            let aid = decode_uri_component(raw_aid)?;
            return appointment_rsvp(state, req, &id, &aid).map(Some);
        }
    }

    // ----- commitments tracker + decision log -----
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "suggestions"
        && method == "GET"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return suggestions_get(state, &id).map(Some);
        }
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "suggestions"
        && ["confirm", "dismiss"].contains(&seg[4])
        && method == "POST"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return suggestion_action(state, req, &id, seg[4]).map(Some);
        }
    }
    if path == "/api/commitments/due" && method == "GET" {
        let db = db(state)?;
        let commitments = list_due_commitments(db).map_err(ApiError::Plain)?;
        return Ok(Some(json_resp(200, json!({ "commitments": commitments }))));
    }
    if path == "/api/nudges" && method == "GET" {
        let db = db(state)?;
        let nudges = list_nudges(db).map_err(ApiError::Plain)?;
        return Ok(Some(json_resp(200, json!({ "nudges": nudges }))));
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "nudges"
        && ["snooze", "dismiss"].contains(&seg[4])
        && method == "POST"
    {
        if let Some(raw_key) = cap(3) {
            let key = decode_uri_component(raw_key)?;
            return nudge_action(state, req, &key, seg[4]).map(Some);
        }
    }
    if path == "/api/commitments/all" && method == "GET" {
        let db = db(state)?;
        let include_archived = req.query_param("include_archived").as_deref() == Some("1");
        let commitments =
            list_all_commitments(db, &q_param(req), include_archived).map_err(ApiError::Plain)?;
        return Ok(Some(json_resp(200, json!({ "commitments": commitments }))));
    }
    if path == "/api/decisions/all" && method == "GET" {
        let db = db(state)?;
        let include_archived = req.query_param("include_archived").as_deref() == Some("1");
        let decisions =
            list_all_decisions(db, &q_param(req), include_archived).map_err(ApiError::Plain)?;
        return Ok(Some(json_resp(200, json!({ "decisions": decisions }))));
    }
    if path == "/api/commitments/export" && method == "GET" {
        return commitments_export(state, req).map(Some);
    }
    if path == "/api/decisions/export" && method == "GET" {
        return decisions_export(state, req).map(Some);
    }
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "commitments"
        && seg[4] == "nudge"
        && method == "POST"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return commitment_nudge(state, &id).map(Some);
        }
    }
    if seg.len() == 4 && seg[1] == "api" && seg[2] == "commitments" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            match method {
                "PATCH" => return commitment_patch(state, req, &id).map(Some),
                "DELETE" => {
                    let db = db(state)?;
                    if !delete_commitment(db, &id).map_err(ApiError::Plain)? {
                        return Ok(Some(err_resp(404, "not found")));
                    }
                    return Ok(Some(json_resp(200, json!({ "ok": true }))));
                }
                _ => {}
            }
        }
    }
    if seg.len() == 4 && seg[1] == "api" && seg[2] == "decisions" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            match method {
                "PATCH" => return decision_patch(state, req, &id).map(Some),
                "DELETE" => {
                    let db = db(state)?;
                    if !delete_decision(db, &id).map_err(ApiError::Plain)? {
                        return Ok(Some(err_resp(404, "not found")));
                    }
                    return Ok(Some(json_resp(200, json!({ "ok": true }))));
                }
                _ => {}
            }
        }
    }
    if seg.len() == 5 && seg[1] == "api" && seg[2] == "conversations" && seg[4] == "commitments" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            let db = db(state)?;
            if db.get_conversation(&id)?.is_none() {
                return Ok(Some(err_resp(404, "not found")));
            }
            match method {
                "GET" => return conv_commitments_get(state, req, &id).map(Some),
                "POST" => return conv_commitments_post(state, req, &id).map(Some),
                _ => {}
            }
        }
    }
    if seg.len() == 5 && seg[1] == "api" && seg[2] == "conversations" && seg[4] == "decisions" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            let db = db(state)?;
            if db.get_conversation(&id)?.is_none() {
                return Ok(Some(err_resp(404, "not found")));
            }
            match method {
                "GET" => return conv_decisions_get(state, req, &id).map(Some),
                "POST" => return conv_decisions_post(state, req, &id).map(Some),
                _ => {}
            }
        }
    }

    // ----- manual poll / mail migration -----
    if path == "/api/poll" && method == "POST" {
        return poll_post(state).map(Some);
    }
    if path == "/api/migrate-participants" && method == "POST" {
        return migrate_participants_post(state, req).map(Some);
    }

    // ----- shared files -----
    if seg.len() == 5
        && seg[1] == "api"
        && seg[2] == "conversations"
        && seg[4] == "files"
        && method == "GET"
    {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return conversation_files(state, req, &id).map(Some);
        }
    }
    if seg.len() == 4 && seg[1] == "api" && seg[2] == "attachments" && method == "GET" {
        if let Some(raw_id) = cap(3) {
            let id = decode_uri_component(raw_id)?;
            return attachment_download(state, &id).map(Some);
        }
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn fixture(tag: &str) -> (PathBuf, AppState) {
        let root =
            std::env::temp_dir().join(format!("relay-rs-server-test-{}-{tag}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let public = root.join("public");
        let data = root.join("data");
        fs::create_dir_all(&public).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(public.join("index.html"), "<html>relay</html>").unwrap();
        let state =
            AppState::new(public, data, Settings::default()).with_db(Db::open_in_memory().unwrap());
        (root, state)
    }

    fn call(state: &AppState, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let (path, query) = match path.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (path.to_string(), String::new()),
        };
        let req = Request {
            method: method.to_string(),
            path,
            query,
            version: (1, 1),
            headers: vec![("content-type".to_string(), "application/json".to_string())],
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        };
        let resp = crate::app::handle(state, &req);
        let v = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        (resp.status, v)
    }

    fn set_setting(state: &AppState, section: &str, field: &str, v: Value) {
        state.settings.write().unwrap().set(section, field, v);
    }

    fn add_contact(state: &AppState, name: &str, extra: Value) -> Value {
        let mut b = json!({ "name": name });
        if let (Value::Object(o), Value::Object(e)) = (&mut b, extra) {
            o.extend(e);
        }
        let (status, v) = call(state, "POST", "/api/contacts", Some(b));
        assert_eq!(status, 201, "{v}");
        v["contact"].clone()
    }

    /// Stub SMTP (plain, no auth): accepts `conns` connections, captures
    /// RCPT lines + DATA payloads.
    fn smtp_stub(conns: usize) -> (u16, mpsc::Receiver<(Vec<String>, String)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for _ in 0..conns {
                let Ok((sock, _)) = listener.accept() else {
                    return;
                };
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .ok();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut writer = sock;
                let _ = writer.write_all(b"220 stub ESMTP ready\r\n");
                let mut rcpts = Vec::new();
                let mut data = String::new();
                let mut in_data = false;
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    if in_data {
                        if line == ".\r\n" {
                            in_data = false;
                            let _ = writer.write_all(b"250 queued\r\n");
                        } else {
                            data.push_str(&line);
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("QUIT") {
                        let _ = writer.write_all(b"221 bye\r\n");
                        break;
                    } else if upper.starts_with("EHLO") {
                        let _ = writer.write_all(b"250 stub greets you\r\n");
                    } else if upper.starts_with("RCPT") {
                        rcpts.push(line.trim().to_string());
                        let _ = writer.write_all(b"250 ok\r\n");
                    } else if upper.starts_with("DATA") {
                        let _ = writer.write_all(b"354 go ahead\r\n");
                        in_data = true;
                    } else {
                        let _ = writer.write_all(b"250 ok\r\n");
                    }
                }
                let _ = tx.send((rcpts, data));
            }
        });
        (port, rx)
    }

    fn smtp_settings(state: &AppState, port: u16) {
        set_setting(state, "smtp", "host", json!("127.0.0.1"));
        set_setting(state, "smtp", "port", json!(port));
        set_setting(state, "smtp", "secure", json!("none"));
        set_setting(state, "smtp", "from", json!("me@example.com"));
    }

    /// One-shot HTTP stub: captures the request, replies with `reply`.
    fn http_stub(reply: &'static str) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            if let Ok((mut sock, _)) = listener.accept() {
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .ok();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                // Read until headers + content-length body are in.
                loop {
                    match sock.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            let text = String::from_utf8_lossy(&buf);
                            if let Some(p) = text.find("\r\n\r\n") {
                                let head = &text[..p];
                                let len: usize = head
                                    .lines()
                                    .filter_map(|l| l.split_once(':'))
                                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                                    .and_then(|(_, v)| v.trim().parse().ok())
                                    .unwrap_or(0);
                                if buf.len() >= p + 4 + len {
                                    break;
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
                let _ = sock.write_all(reply.as_bytes());
            }
        });
        (port, rx)
    }

    #[test]
    fn pure_helpers() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            avatar_url("  MyEmailAddress@example.com ").unwrap(),
            "https://www.gravatar.com/avatar/0bc83cb571cd1c50ba6f3e8a78ef1346?s=128&d=404"
        );
        assert_eq!(avatar_url("nope"), None);
        assert_eq!(pick_color(""), "#0a84ff");
        assert_eq!(clean_photo(Some(&json!(""))), Some(String::new()));
        assert_eq!(
            clean_photo(Some(&json!("data:image/png;base64,iVBORw0="))),
            Some("data:image/png;base64,iVBORw0=".to_string())
        );
        assert_eq!(clean_photo(Some(&json!("data:text/html;base64,x"))), None);
        assert_eq!(parse_cadence(None, Some(7)), Ok(Some(7)));
        assert_eq!(parse_cadence(Some(&Value::Null), Some(7)), Ok(None));
        assert_eq!(parse_cadence(Some(&json!("14")), Some(7)), Ok(Some(14)));
        assert!(parse_cadence(Some(&json!(5)), Some(7)).is_err());
        assert_eq!(extract_agent_text("{\"text\":\" hi \"}"), "hi");
        assert_eq!(extract_agent_text("{\"reply\":\"yo\"}"), "yo");
        assert_eq!(extract_agent_text("\"bare\""), "bare");
        assert_eq!(extract_agent_text(" plain "), "plain");
        assert_eq!(clean_upload_name("a/b\\c.txt"), "c.txt");
        assert_eq!(clean_upload_name(""), "file");
        // atErr mapping
        let (st, _) = at_err_parts(&ApiError::Matrix(MatrixError {
            status: 403,
            message: "x".into(),
        }));
        assert_eq!(st, 401);
        let (st, _) = at_err_parts(&ApiError::Smtp(SmtpError {
            status: 535,
            message: "x".into(),
        }));
        assert_eq!(st, 502);
        let (st, _) = at_err_parts(&ApiError::Plain("x".into()));
        assert_eq!(st, 500);
    }

    #[test]
    fn contacts_crud_validation_and_agent_secrets() {
        let (root, state) = fixture("contacts");
        let (st, v) = call(
            &state,
            "POST",
            "/api/contacts",
            Some(json!({ "name": "  " })),
        );
        assert_eq!((st, v["error"].as_str()), (400, Some("Give them a name.")));
        let (st, _) = call(
            &state,
            "POST",
            "/api/contacts",
            Some(json!({ "name": "A", "cadence_days": 5 })),
        );
        assert_eq!(st, 400);
        let (st, _) = call(
            &state,
            "POST",
            "/api/contacts",
            Some(json!({ "name": "A", "photo": "nope" })),
        );
        assert_eq!(st, 400);

        let ada = add_contact(
            &state,
            "Ada",
            json!({ "email": " ADA@Example.COM ", "gv_number": "513-967-2841" }),
        );
        assert_eq!(ada["email"], "ada@example.com");
        assert_eq!(ada["agent_url_set"], false);
        assert!(ada.get("agent_url").is_none());
        let ada_id = ada["id"].as_str().unwrap().to_string();

        let (st, v) = call(&state, "GET", "/api/contacts", None);
        assert_eq!(st, 200);
        assert_eq!(v["contacts"][0]["channels"], json!(["email", "sms"]));
        assert!(v["contacts"][0]["conversation_id"].is_string());
        assert!(v["contacts"][0]["avatar_url"]
            .as_str()
            .unwrap()
            .contains("gravatar"));
        assert_eq!(v["maxPeople"], 8);

        // Agent contact: URL required, secret never returned.
        let (st, _) = call(
            &state,
            "POST",
            "/api/contacts",
            Some(json!({ "name": "Bot", "kind": "agent" })),
        );
        assert_eq!(st, 400);
        let bot = add_contact(
            &state,
            "Bot",
            json!({
                "kind": "agent", "agent_url": "http://127.0.0.1:9/chat",
                "agent_secret": "shh", "email": "ignored@example.com",
            }),
        );
        assert_eq!(bot["email"], "");
        assert_eq!(bot["agent_url_set"], true);
        assert_eq!(bot["has_agent_secret"], true);
        let bot_id = bot["id"].as_str().unwrap().to_string();

        // PATCH __KEEP__ keeps the endpoint; kind flip clears it.
        let (st, v) = call(
            &state,
            "PATCH",
            &format!("/api/contacts/{bot_id}"),
            Some(json!({ "name": "Bot2", "agent_url": "__KEEP__" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["contact"]["agent_url_set"], true);
        let (st, v) = call(
            &state,
            "PATCH",
            &format!("/api/contacts/{bot_id}"),
            Some(json!({ "kind": "person" })),
        );
        assert_eq!(st, 200);
        assert_eq!(v["contact"]["agent_url_set"], false);
        assert_eq!(v["contact"]["has_agent_secret"], false);

        // Archive hides from active list; unarchive restores.
        let (st, _) = call(
            &state,
            "PATCH",
            &format!("/api/contacts/{ada_id}"),
            Some(json!({ "archived": true })),
        );
        assert_eq!(st, 200);
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        assert_eq!(v["archived"].as_array().unwrap().len(), 1);
        let (st, _) = call(
            &state,
            "PATCH",
            &format!("/api/contacts/{ada_id}"),
            Some(json!({ "archived": 0 })),
        );
        assert_eq!(st, 200);

        let (st, _) = call(&state, "GET", "/api/contacts/nope", None);
        assert_eq!(st, 404);
        let (st, _) = call(&state, "DELETE", &format!("/api/contacts/{ada_id}"), None);
        assert_eq!(st, 200);
        let (st, _) = call(&state, "GET", &format!("/api/contacts/{ada_id}"), None);
        assert_eq!(st, 404);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn contacts_cap_and_unarchive_block() {
        let (root, state) = fixture("cap");
        let mut ids = Vec::new();
        for i in 0..8 {
            ids.push(
                add_contact(&state, &format!("P{i}"), json!({}))["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (st, v) = call(
            &state,
            "POST",
            "/api/contacts",
            Some(json!({ "name": "Ninth" })),
        );
        assert_eq!(st, 400);
        assert!(v["error"]
            .as_str()
            .unwrap()
            .contains("inner circle is full"));
        // Archive one, add a ninth, then unarchiving is blocked.
        call(
            &state,
            "PATCH",
            &format!("/api/contacts/{}", ids[0]),
            Some(json!({ "archived": true })),
        );
        add_contact(&state, "Ninth", json!({}));
        let (st, _) = call(
            &state,
            "PATCH",
            &format!("/api/contacts/{}", ids[0]),
            Some(json!({ "archived": false })),
        );
        assert_eq!(st, 400);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_lifecycle_and_promote() {
        let (root, state) = fixture("staged");
        let (st, v) = call(
            &state,
            "POST",
            "/api/staged",
            Some(json!({
                "name": "New Face", "channel": "email", "handle": "Face@Example.com",
                "met_where": "the market", "met_about": "sourdough",
            })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["staged"]["handle"], "face@example.com");
        assert_eq!(v["staged"]["days_left"], 14);
        assert!(v["staged"]["member_id"]
            .as_str()
            .unwrap()
            .starts_with("staged:"));
        let sid = v["staged"]["id"].as_str().unwrap().to_string();

        let (st, v) = call(&state, "GET", &format!("/api/staged/{sid}/draft"), None);
        assert_eq!(st, 200);
        assert!(v["draft"].as_str().unwrap().contains("the market"));

        // 1:1 thread, then promote carries it over.
        let (st, v) = call(
            &state,
            "POST",
            "/api/conversations",
            Some(json!({
                "member_ids": [format!("staged:{sid}")],
            })),
        );
        assert_eq!(st, 201, "{v}");
        let conv_id = v["conversation"]["id"].as_str().unwrap().to_string();
        let (st, _) = call(
            &state,
            "POST",
            "/api/conversations",
            Some(json!({
                "member_ids": [format!("staged:{sid}"), "whoever"],
            })),
        );
        assert_eq!(st, 400);

        let (st, v) = call(&state, "POST", &format!("/api/staged/{sid}/extend"), None);
        assert_eq!(st, 200, "{v}");
        let (st, _) = call(&state, "POST", &format!("/api/staged/{sid}/extend"), None);
        assert_eq!(st, 409);

        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/staged/{sid}/promote"),
            Some(json!({})),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["contact"]["email"], "face@example.com");
        assert!(v["contact"]["notes"]
            .as_str()
            .unwrap()
            .contains("Met at the market"));
        assert_eq!(v["archived"], Value::Null);
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv_id}"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["conversation"]["title"], "New Face");
        // Promoted entries are gone from the shelf and can't re-promote.
        let (_, v) = call(&state, "GET", "/api/staged", None);
        assert_eq!(v["staged"].as_array().unwrap().len(), 0);
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/staged/{sid}/promote"),
            Some(json!({})),
        );
        assert_eq!(st, 404);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn staged_promote_full_circle_swap() {
        let (root, state) = fixture("swap");
        let mut ids = Vec::new();
        for i in 0..8 {
            ids.push(
                add_contact(&state, &format!("P{i}"), json!({}))["id"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
        let (_, v) = call(
            &state,
            "POST",
            "/api/staged",
            Some(json!({
                "name": "Swap In", "channel": "sms", "handle": "5139672841",
            })),
        );
        let sid = v["staged"]["id"].as_str().unwrap().to_string();
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/staged/{sid}/promote"),
            Some(json!({})),
        );
        assert_eq!(st, 409, "{v}");
        assert_eq!(v["contacts"].as_array().unwrap().len(), 8);
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/staged/{sid}/promote"),
            Some(json!({ "archive_id": "nope" })),
        );
        assert_eq!(st, 400);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/staged/{sid}/promote"),
            Some(json!({ "archive_id": ids[0] })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["archived"], json!(ids[0]));
        assert_eq!(v["contact"]["gv_number"], "5139672841");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conversations_groups_list_patch_archive() {
        let (root, state) = fixture("convs");
        let a = add_contact(&state, "Ada", json!({ "email": "ada@example.com" }));
        let b = add_contact(&state, "Bo", json!({}));
        let (a_id, b_id) = (a["id"].as_str().unwrap(), b["id"].as_str().unwrap());

        let (st, _) = call(
            &state,
            "POST",
            "/api/conversations",
            Some(json!({ "member_ids": ["ghost"] })),
        );
        assert_eq!(st, 400);
        let (st, v) = call(
            &state,
            "POST",
            "/api/conversations",
            Some(json!({
                "name": "Crew", "member_ids": [a_id, b_id],
            })),
        );
        assert_eq!(st, 201, "{v}");
        let gid = v["conversation"]["id"].as_str().unwrap().to_string();
        assert!(v["conversation"].get("archived").is_none());

        let (st, v) = call(&state, "GET", &format!("/api/conversations/{gid}"), None);
        assert_eq!(st, 200);
        assert_eq!(v["conversation"]["title"], "Crew");
        assert_eq!(v["conversation"]["is_group"], true);
        assert_eq!(v["conversation"]["channels"], json!([]));
        assert_eq!(
            v["conversation"]["hints"]["email"],
            "Add SMTP in Settings to send email."
        );
        assert_eq!(v["conversation"]["members"].as_array().unwrap().len(), 2);

        // List includes DMs + group; archive filter splits them.
        let (_, v) = call(&state, "GET", "/api/conversations", None);
        assert_eq!(v["conversations"].as_array().unwrap().len(), 3);
        let (st, v) = call(
            &state,
            "PATCH",
            &format!("/api/conversations/{gid}"),
            Some(json!({
                "name": "Crew 2", "archived": true,
            })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["conversation"]["name"], "Crew 2");
        assert_eq!(v["conversation"]["archived"], 1);
        let (_, v) = call(&state, "GET", "/api/conversations", None);
        assert_eq!(v["conversations"].as_array().unwrap().len(), 2);
        let (_, v) = call(&state, "GET", "/api/conversations?archived=1", None);
        assert_eq!(v["conversations"].as_array().unwrap().len(), 1);
        assert_eq!(v["conversations"][0]["title"], "Crew 2");

        // Missing conversation 404s for any method; read/seed gates.
        let (st, _) = call(&state, "PUT", "/api/conversations/ghost", None);
        assert_eq!(st, 404);
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/conversations/{gid}/read"),
            None,
        );
        assert_eq!(st, 200);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{gid}/seed-email"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["reason"], "group");
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        let ada_conv = v["contacts"][0]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (_, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{ada_conv}/seed-email"),
            None,
        );
        assert_eq!(v["reason"], "imap-not-configured");

        let (st, _) = call(&state, "DELETE", &format!("/api/conversations/{gid}"), None);
        assert_eq!(st, 200);
        let (st, _) = call(&state, "GET", &format!("/api/conversations/{gid}"), None);
        assert_eq!(st, 404);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn messages_email_send_multipart_invite_and_retry() {
        let (root, state) = fixture("msgs");
        let ada = add_contact(&state, "Ada", json!({ "email": "ada@example.com" }));
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        let conv = v["contacts"][0]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let _ = ada;

        // Channel validation before any send.
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({ "body": "hi" })),
        );
        assert_eq!((st, v["error"].as_str()), (400, Some("Pick a channel.")));
        // Email not configured yet: channel unavailable -> failed row kept.
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "email", "body": "hello ada",
            })),
        );
        assert_eq!(st, 500, "{v}");
        assert_eq!(v["failed_message"]["status"], "failed");
        let failed_id = v["failed_message"]["id"].as_str().unwrap().to_string();

        // Bring SMTP up; retry flips the same row to sent.
        let (port, rx) = smtp_stub(3);
        smtp_settings(&state, port);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages/{failed_id}/retry"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["message"]["id"], json!(failed_id));
        assert_eq!(v["message"]["status"], "sent");
        assert_eq!(v["message"]["subject"], "Message for Ada");
        let (rcpts, data) = rx.recv().unwrap();
        assert_eq!(rcpts, vec!["RCPT TO:<ada@example.com>".to_string()]);
        assert!(data.contains("hello ada"));
        // Sent rows can't be retried again.
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages/{failed_id}/retry"),
            None,
        );
        assert_eq!(st, 400);

        // Multipart with a file + inline invite.
        let boundary = "----relaytest";
        let mut body = Vec::new();
        let field = |body: &mut Vec<u8>, name: &str, value: &str| {
            body.extend_from_slice(
                format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
                .as_bytes(),
            );
        };
        field(&mut body, "channel", "email");
        field(&mut body, "body", "see attached");
        field(&mut body, "event", "{\"title\":\"Lunch\",\"starts_at\":\"2026-12-28T17:00:00.000Z\",\"ends_at\":\"2026-12-28T18:00:00.000Z\"}");
        body.extend_from_slice(format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nfile-bytes\r\n--{boundary}--\r\n"
        ).as_bytes());
        let req = Request {
            method: "POST".to_string(),
            path: format!("/api/conversations/{conv}/messages"),
            query: String::new(),
            version: (1, 1),
            headers: vec![(
                "content-type".to_string(),
                format!("multipart/form-data; boundary={boundary}"),
            )],
            body,
        };
        let resp = crate::app::handle(&state, &req);
        assert_eq!(resp.status, 201, "{}", String::from_utf8_lossy(&resp.body));
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        let atts = v["message"]["attachments"].as_array().unwrap();
        assert_eq!(atts.len(), 2);
        assert_eq!(atts[0]["filename"], "note.txt");
        assert_eq!(atts[1]["filename"], "invite.ics");
        assert_eq!(v["message"]["appointment"]["title"], "Lunch");
        assert_eq!(v["message"]["appointment"]["status"], "sent");
        // Bytes landed on disk under the attachment id.
        let att_id = atts[0]["id"].as_str().unwrap();
        let on_disk = fs::read(state.data_dir.join("attachments").join(att_id)).unwrap();
        assert_eq!(on_disk, b"file-bytes");
        let (_rcpts, data) = rx.recv().unwrap();
        assert!(data.contains("note.txt"));
        assert!(data.contains("invite.ics"));

        // Invite validation errors.
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "email", "body": "x", "event": { "starts_at": "2026-12-28T17:00:00Z", "ends_at": "2026-12-28T18:00:00Z" },
            })),
        );
        assert_eq!(
            (st, v["error"].as_str()),
            (400, Some("Give the invitation a title."))
        );

        // List: chronological, limit + datatype-mismatch parity.
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/messages"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["messages"].as_array().unwrap().len(), 2);
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/messages?limit=1"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["messages"].as_array().unwrap().len(), 1);
        let (st, _) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/messages?limit=abc"),
            None,
        );
        assert_eq!(st, 500);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn messages_sms_gv_threading_and_matrix() {
        let (root, state) = fixture("sms");
        add_contact(
            &state,
            "Ada",
            json!({
                "email": "ada@example.com", "gv_number": "5139672841",
                "matrix_room_id": "!room:example.org",
            }),
        );
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        let conv = v["contacts"][0]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();

        // Recorded GV forward -> SMS goes out as a reply to it.
        state
            .db
            .as_ref()
            .unwrap()
            .kv_set(
                "gv:reply:5139672841",
                &json!({
                    "messageId": "<gv1@google.com>",
                    "from": "Ada <15139672841.ABC@txt.voice.google.com>",
                    "subject": "Text message from Ada",
                })
                .to_string(),
            )
            .unwrap();
        let (port, rx) = smtp_stub(1);
        smtp_settings(&state, port);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "sms", "body": "texting you",
            })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["message"]["subject"], "");
        let (rcpts, data) = rx.recv().unwrap();
        assert_eq!(
            rcpts,
            vec!["RCPT TO:<15139672841.ABC@txt.voice.google.com>".to_string()]
        );
        assert!(data.contains("In-Reply-To: <gv1@google.com>"));
        assert!(data.contains("Subject: Re: Text message from Ada"));

        // Matrix send against a stub homeserver.
        let (mport, mrx) = http_stub(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 21\r\n\r\n{\"event_id\":\"$ev1:x\"}",
        );
        set_setting(
            &state,
            "matrix",
            "homeserver",
            json!(format!("http://127.0.0.1:{mport}")),
        );
        set_setting(&state, "matrix", "token", json!("tok"));
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "matrix", "body": "matrix hi",
            })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["message"]["external_id"], "matrix:$ev1:x");
        let req = mrx.recv().unwrap();
        assert!(req.contains("PUT /_matrix/client/v3/rooms/"));
        assert!(req.contains("matrix hi"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn agent_conversation_flow() {
        let (root, state) = fixture("agent");
        let (port, rx) = http_stub(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 24\r\n\r\n{\"text\":\"agent says hi\"}",
        );
        add_contact(
            &state,
            "Bot",
            json!({
                "kind": "agent",
                "agent_url": format!("http://127.0.0.1:{port}/chat"),
                "agent_secret": "shh",
            }),
        );
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        let conv = v["contacts"][0]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let (_, v) = call(&state, "GET", &format!("/api/conversations/{conv}"), None);
        assert_eq!(v["conversation"]["channels"], json!(["agent"]));

        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "email", "body": "hi",
            })),
        );
        assert_eq!(st, 400);
        assert!(v["error"].as_str().unwrap().contains("AI agent"));

        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "agent", "body": "hello bot",
            })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["message"]["direction"], "out");
        let req = rx.recv().unwrap();
        assert!(req.contains("x-agent-secret: shh"));
        assert!(req.contains(&format!("\"session\":\"relay:{conv}\"")));
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/messages"),
            None,
        );
        let msgs = v["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1]["body"], "agent says hi");
        assert_eq!(msgs[1]["direction"], "in");

        // Unreachable agent: notice lands in-thread, send still 201.
        let (st, _) = call(
            &state,
            "PATCH",
            &format!(
                "/api/contacts/{}",
                v["messages"][0]["participants"]
                    .as_str()
                    .unwrap()
                    .trim_matches(|c| c == '[' || c == ']' || c == '"')
            ),
            Some(json!({
                "agent_url": "http://127.0.0.1:1/chat",
            })),
        );
        assert_eq!(st, 200);
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/messages"),
            Some(json!({
                "channel": "agent", "body": "again",
            })),
        );
        assert_eq!(st, 201);
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/messages"),
            None,
        );
        let msgs = v["messages"].as_array().unwrap();
        let last = msgs.last().unwrap();
        assert!(
            last["body"]
                .as_str()
                .unwrap()
                .starts_with("Agent unreachable: "),
            "{last}"
        );
        assert!(!last["body"].as_str().unwrap().contains("127.0.0.1:1"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn multipart_limits_and_parse_errors() {
        let (root, state) = fixture("multi");
        add_contact(&state, "Ada", json!({ "email": "ada@example.com" }));
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        let conv = v["contacts"][0]["conversation_id"]
            .as_str()
            .unwrap()
            .to_string();
        let post = |body: Vec<u8>, ct: &str| -> (u16, Value) {
            let req = Request {
                method: "POST".to_string(),
                path: format!("/api/conversations/{conv}/messages"),
                query: String::new(),
                version: (1, 1),
                headers: vec![("content-type".to_string(), ct.to_string())],
                body,
            };
            let resp = crate::app::handle(&state, &req);
            (
                resp.status,
                serde_json::from_slice(&resp.body).unwrap_or(Value::Null),
            )
        };
        // 11 files -> cap error.
        let mut body = Vec::new();
        for i in 0..11 {
            body.extend_from_slice(format!(
                "--B\r\nContent-Disposition: form-data; name=\"f{i}\"; filename=\"f{i}.txt\"\r\n\r\nx\r\n"
            ).as_bytes());
        }
        body.extend_from_slice(b"--B--\r\n");
        let (st, v) = post(body, "multipart/form-data; boundary=B");
        assert_eq!(st, 400);
        assert_eq!(v["error"], "At most 10 files per message.");
        // No boundary -> parse error 400.
        let (st, _) = post(b"garbage".to_vec(), "multipart/form-data");
        assert_eq!(st, 400);
        // Files on sms -> channel error (before invite/send).
        let body = b"--B\r\nContent-Disposition: form-data; name=\"channel\"\r\n\r\nsms\r\n--B\r\nContent-Disposition: form-data; name=\"body\"\r\n\r\nhi\r\n--B\r\nContent-Disposition: form-data; name=\"f\"; filename=\"a.txt\"\r\n\r\nx\r\n--B--\r\n".to_vec();
        let (st, v) = post(body, "multipart/form-data; boundary=B");
        assert_eq!(st, 400);
        assert!(v["error"]
            .as_str()
            .unwrap()
            .contains("Files can only be sent by email"));
        let _ = fs::remove_dir_all(&root);
    }

    fn conv_of(state: &AppState, name: &str, email: &str) -> String {
        add_contact(state, name, json!({ "email": email }));
        let (_, v) = call(state, "GET", "/api/contacts", None);
        v["contacts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()["conversation_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn insert_appt(
        state: &AppState,
        conv: &str,
        title: &str,
        status: &str,
        organizer: &str,
    ) -> String {
        state
            .db
            .as_ref()
            .unwrap()
            .insert_appointment(NewAppointment {
                conversation_id: conv.to_string(),
                uid: Some(format!("uid-{title}@relay")),
                title: title.to_string(),
                starts_at: "2027-01-02T17:00:00.000Z".to_string(),
                ends_at: "2027-01-02T18:00:00.000Z".to_string(),
                organizer: Some(organizer.to_string()),
                status: Some(status.to_string()),
                ..Default::default()
            })
            .unwrap()
            .id
    }

    #[test]
    fn appointments_diary_status_and_remove() {
        let (root, state) = fixture("appts");
        let conv = conv_of(&state, "Ada", "ada@example.com");
        let other = conv_of(&state, "Bo", "bo@example.com");

        let (st, _) = call(&state, "GET", "/api/conversations/ghost/appointments", None);
        assert_eq!(st, 404);
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/appointments"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["appointments"], json!([]));

        let post = |b: Value| {
            call(
                &state,
                "POST",
                &format!("/api/conversations/{conv}/appointments"),
                Some(b),
            )
        };
        let (st, v) =
            post(json!({ "starts_at": "2027-01-02T17:00:00Z", "ends_at": "2027-01-02T18:00:00Z" }));
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Give the entry a title.")
        );
        let (st, v) =
            post(json!({ "title": "X", "starts_at": "soon", "ends_at": "2027-01-02T18:00:00Z" }));
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Pick a start and end time.")
        );
        let (st, v) = post(
            json!({ "title": "X", "starts_at": "2027-01-02T18:00:00Z", "ends_at": "2027-01-02T17:00:00Z" }),
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "The end time has to be after the start time.")
        );
        let (st, v) = post(json!({
            "title": "  Diary entry  ",
            "starts_at": "2027-01-02T12:00:00-05:00",
            "ends_at": "2027-01-02T13:00:00-05:00",
            "location": "Cafe",
        }));
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["appointment"]["title"], "Diary entry");
        assert_eq!(v["appointment"]["status"], "planned");
        assert_eq!(v["appointment"]["starts_at"], "2027-01-02T17:00:00.000Z");
        assert_eq!(v["appointment"]["location"], "Cafe");

        // Status route: bad value, happy path, wrong conversation 404s.
        let invite = insert_appt(&state, &conv, "Dinner", "received", "org@example.com");
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{invite}/status"),
            Some(json!({ "status": "maybe" })),
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Pick accepted, declined, or cancelled.")
        );
        let (st, _) = call(
            &state,
            "POST",
            &format!("/api/conversations/{other}/appointments/{invite}/status"),
            Some(json!({ "status": "accepted" })),
        );
        assert_eq!(st, 404);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{invite}/status"),
            Some(json!({ "status": "accepted" })),
        );
        assert_eq!(st, 200);
        assert_eq!(v["appointment"]["status"], "accepted");
        // Answered invites are history: DELETE 404s.
        let (st, _) = call(
            &state,
            "DELETE",
            &format!("/api/conversations/{conv}/appointments/{invite}"),
            None,
        );
        assert_eq!(st, 404);

        // Pending invite removes, then stays gone; diary hides removed.
        let pending = insert_appt(&state, &conv, "Tentative", "sent", "");
        let (st, v) = call(
            &state,
            "DELETE",
            &format!("/api/conversations/{conv}/appointments/{pending}"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["removed"], true);
        assert_eq!(v["appointment"]["status"], "removed");
        let (st, _) = call(
            &state,
            "DELETE",
            &format!("/api/conversations/{conv}/appointments/{pending}"),
            None,
        );
        assert_eq!(st, 404);
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/appointments"),
            None,
        );
        let titles: Vec<&str> = v["appointments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["title"].as_str().unwrap())
            .collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&"Diary entry") && titles.contains(&"Dinner"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn calendar_sync_and_import() {
        let (root, state) = fixture("calsync");
        let conv = conv_of(&state, "Ada", "ada@example.com");

        // No feed configured.
        let (st, v) = call(&state, "POST", "/api/calendar/sync", None);
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Set your calendar feed URL in Settings first.")
        );
        // Unreachable feed: 502, and the secret URL never leaks.
        set_setting(
            &state,
            "calendar",
            "feedUrl",
            json!("http://127.0.0.1:1/secret-feed-token.ics"),
        );
        let (st, v) = call(&state, "POST", "/api/calendar/sync", None);
        assert_eq!(st, 502, "{v}");
        assert!(!v["error"].as_str().unwrap().contains("secret-feed-token"));

        // Stub feed with one event naming Ada.
        let feed = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:lunch@t\r\nDTSTART:20270102T170000Z\r\nDTEND:20270102T180000Z\r\nSUMMARY:Lunch\r\nATTENDEE:mailto:ada@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR";
        let reply: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/calendar\r\nContent-Length: {}\r\n\r\n{feed}",
                feed.len()
            )
            .into_boxed_str(),
        );
        let (port, _rx) = http_stub(reply);
        set_setting(
            &state,
            "calendar",
            "feedUrl",
            json!(format!("http://127.0.0.1:{port}/feed.ics")),
        );
        let (st, v) = call(&state, "POST", "/api/calendar/sync", None);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["events"].as_array().unwrap().len(), 1);
        assert_eq!(v["events"][0]["key"], "lunch@t::2027-01-02T17:00:00.000Z");
        assert_eq!(v["events"][0]["matches"][0]["confidence"], "email");
        assert!(!v["fetched_at"].as_str().unwrap().is_empty());
        // lastSyncAt persisted to config.json.
        let saved = fs::read_to_string(state.config_path()).unwrap();
        assert!(saved.contains("\"lastSyncAt\""), "{saved}");
        assert!(saved.contains(&format!("127.0.0.1:{port}")));

        // Garbage feed: parse error is a 400.
        let (port, _rx) = http_stub("HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello");
        set_setting(
            &state,
            "calendar",
            "feedUrl",
            json!(format!("http://127.0.0.1:{port}/feed.ics")),
        );
        let (st, v) = call(&state, "POST", "/api/calendar/sync", None);
        assert_eq!(st, 400, "{v}");
        assert!(v["error"].as_str().unwrap().contains("No calendar events"));

        // Import: empty selection, then a mixed batch.
        let (st, v) = call(
            &state,
            "POST",
            "/api/calendar/import",
            Some(json!({ "items": [] })),
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Nothing selected to import.")
        );
        let item = |key: &str, extra: Value| {
            let mut it = json!({
                "key": key,
                "summary": "Lunch",
                "start": "2027-01-02T17:00:00.000Z",
                "end": "2027-01-02T18:00:00.000Z",
                "conversation_id": conv,
            });
            if let (Value::Object(o), Value::Object(e)) = (&mut it, extra) {
                o.extend(e);
            }
            it
        };
        let long_summary = "L".repeat(250);
        let (st, v) = call(
            &state,
            "POST",
            "/api/calendar/import",
            Some(json!({ "items": [
                item("lunch@t::2027-01-02T17:00:00.000Z", json!({ "summary": long_summary })),
                item("lunch@t::2027-01-02T17:00:00.000Z", json!({})),
                item("gone@t::x", json!({ "cancelled": true })),
                item("bad@t::x", json!({ "end": "2027-01-02T16:00:00.000Z" })),
                item("orphan@t::x", json!({ "conversation_id": "ghost" })),
                item("noname@t::x", json!({ "summary": "  " })),
            ]})),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["imported"], 1);
        assert_eq!(v["skipped"], 5);
        let statuses: Vec<&str> = v["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["status"].as_str().unwrap())
            .collect();
        assert_eq!(
            statuses,
            [
                "imported",
                "already_imported",
                "cancelled",
                "invalid",
                "no_conversation",
                "invalid"
            ]
        );
        assert_eq!(v["results"][0]["conversation_id"], json!(conv));
        // Title sliced to 200 on the stored diary entry.
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/appointments"),
            None,
        );
        assert_eq!(v["appointments"].as_array().unwrap().len(), 1);
        assert_eq!(v["appointments"][0]["title"].as_str().unwrap().len(), 200);
        assert_eq!(v["appointments"][0]["status"], "planned");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn appointment_rsvp_emails_organizer() {
        let (root, state) = fixture("rsvp");
        let conv = conv_of(&state, "Ada", "ada@example.com");
        let invite = insert_appt(&state, &conv, "Dinner", "received", "org@example.com");

        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{invite}/rsvp"),
            Some(json!({ "response": "maybe" })),
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Pick accepted or declined.")
        );

        // Happy path over stub SMTP: METHOD:REPLY .ics to the organizer,
        // diary updated, outbound message recorded in the thread.
        let (port, rx) = smtp_stub(1);
        smtp_settings(&state, port);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{invite}/rsvp"),
            Some(json!({ "response": "accepted" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rsvp"], true);
        assert_eq!(v["appointment"]["status"], "accepted");
        assert_eq!(v["message"]["body"], "Accepted: Dinner");
        assert_eq!(v["message"]["channel"], "email");
        let (rcpts, data) = rx.recv().unwrap();
        assert!(rcpts[0].contains("org@example.com"), "{rcpts:?}");
        assert!(data.contains("Subject: Accepted: Dinner"), "{data}");
        assert!(data.contains("reply.ics"), "{data}");

        // Organizer is ourselves: local update only, no mail.
        let own = insert_appt(&state, &conv, "Solo", "received", "Me@Example.com");
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{own}/rsvp"),
            Some(json!({ "response": "declined" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rsvp"], false);
        assert_eq!(v["message"], Value::Null);
        assert_eq!(v["appointment"]["status"], "declined");

        // No organizer: local update only.
        let bare = insert_appt(&state, &conv, "Bare", "received", "");
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{bare}/rsvp"),
            Some(json!({ "response": "accepted" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rsvp"], false);

        // SMTP down: diary still records the decision, error reported.
        set_setting(&state, "smtp", "port", json!(1));
        let far = insert_appt(&state, &conv, "Far", "received", "org@example.com");
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/appointments/{far}/rsvp"),
            Some(json!({ "response": "accepted" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rsvp"], false);
        assert_eq!(v["appointment"]["status"], "accepted");
        assert!(!v["rsvp_error"].as_str().unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn conversation_files_search_and_download() {
        let (root, state) = fixture("files");
        let conv = conv_of(&state, "Ada", "ada@example.com");
        let db = state.db.as_ref().unwrap();
        let mk_msg = |created: Option<&str>, direction: &str| {
            db.insert_message(NewMessage {
                conversation_id: conv.clone(),
                channel: "email".to_string(),
                direction: direction.to_string(),
                body: "hi".to_string(),
                created_at: created.map(|s| s.to_string()),
                ..Default::default()
            })
            .unwrap()
            .id
        };
        let attach = |msg: &str, name: &str, mime: &str, bytes: &[u8]| {
            let row = db
                .insert_attachment(msg, name, mime, bytes.len() as i64)
                .unwrap();
            fs::create_dir_all(state.data_dir.join("attachments")).unwrap();
            fs::write(state.data_dir.join("attachments").join(&row.id), bytes).unwrap();
            row.id
        };
        let old_msg = mk_msg(Some("2020-01-01T00:00:00.000Z"), "in");
        attach(&old_msg, "old.txt", "text/plain", b"old");
        let new_msg = mk_msg(None, "in");
        let report = attach(&new_msg, "Report.PDF", "application/pdf", b"%PDF-fake");
        attach(&new_msg, "100%_done.txt", "text/plain", b"done");

        let (st, _) = call(&state, "GET", "/api/conversations/ghost/files", None);
        assert_eq!(st, 404);
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/files?limit=2"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        let names: Vec<&str> = v["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["filename"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 2);
        assert!(names.contains(&"Report.PDF") && names.contains(&"100%_done.txt"));
        assert_eq!(v["files"][0]["direction"], "in");
        assert!(v["files"][0].get("sent_at").is_some());

        // Filename search: case-insensitive, days echoed, old excluded.
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/files?q=report"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["files"].as_array().unwrap().len(), 1);
        assert_eq!(v["q"], "report");
        assert_eq!(v["days"], json!(90));
        // LIKE wildcards in q match literally; fractional days echo raw.
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/files?q=%25_&days=1.5"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["files"].as_array().unwrap().len(), 1);
        assert_eq!(v["files"][0]["filename"], "100%_done.txt");
        assert_eq!(v["days"], json!(1.5));
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/files?q=old&days=30"),
            None,
        );
        assert_eq!(v["files"].as_array().unwrap().len(), 0);
        // Non-integer limit: Bun datatype mismatch 500.
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/files?limit=abc"),
            None,
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (500, "datatype mismatch")
        );

        // Download: bytes, mime, disposition, cache header.
        let req = Request {
            method: "GET".to_string(),
            path: format!("/api/attachments/{report}"),
            query: String::new(),
            version: (1, 1),
            headers: vec![],
            body: vec![],
        };
        let resp = crate::app::handle(&state, &req);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"%PDF-fake");
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "application/pdf"));
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Disposition" && v == "inline; filename=\"Report.PDF\""));
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Cache-Control" && v == "private, max-age=86400"));

        // Quote in filename is stripped from the disposition; empty mime
        // falls back to octet-stream.
        let quoted = attach(&new_msg, "a\"b.txt", "", b"hello");
        let req = Request {
            method: "GET".to_string(),
            path: format!("/api/attachments/{quoted}"),
            query: String::new(),
            version: (1, 1),
            headers: vec![],
            body: vec![],
        };
        let resp = crate::app::handle(&state, &req);
        assert_eq!(resp.status, 200);
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Disposition" && v == "inline; filename=\"ab.txt\""));
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "application/octet-stream"));

        // Missing row vs missing bytes.
        let (st, v) = call(&state, "GET", "/api/attachments/ghost", None);
        assert_eq!((st, v["error"].as_str().unwrap()), (404, "not found"));
        let orphan = db
            .insert_attachment(&new_msg, "gone.txt", "text/plain", 3)
            .unwrap();
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/attachments/{}", orphan.id),
            None,
        );
        assert_eq!((st, v["error"].as_str().unwrap()), (404, "file missing"));
        let _ = fs::remove_dir_all(&root);
    }

    // ---------- unit 11: routes III + poll loops ----------

    fn call_raw(state: &AppState, method: &str, path: &str, body: Option<Value>) -> Response {
        let (path, query) = match path.split_once('?') {
            Some((p, q)) => (p.to_string(), q.to_string()),
            None => (path.to_string(), String::new()),
        };
        let req = Request {
            method: method.to_string(),
            path,
            query,
            version: (1, 1),
            headers: vec![
                ("content-type".to_string(), "application/json".to_string()),
                ("host".to_string(), "localhost:3006".to_string()),
            ],
            body: body.map(|b| b.to_string().into_bytes()).unwrap_or_default(),
        };
        crate::app::handle(state, &req)
    }

    /// HTTP stub answering a sequence of requests, one reply each.
    fn http_stub_seq(replies: Vec<&'static str>) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for reply in replies {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .ok();
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match sock.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            let text = String::from_utf8_lossy(&buf);
                            if let Some(p) = text.find("\r\n\r\n") {
                                let head = &text[..p];
                                let len: usize = head
                                    .lines()
                                    .filter_map(|l| l.split_once(':'))
                                    .find(|(k, _)| k.trim().eq_ignore_ascii_case("content-length"))
                                    .and_then(|(_, v)| v.trim().parse().ok())
                                    .unwrap_or(0);
                                if buf.len() >= p + 4 + len {
                                    break;
                                }
                            }
                        }
                    }
                }
                let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
                let _ = sock.write_all(reply.as_bytes());
            }
        });
        (port, rx)
    }

    #[test]
    fn settings_feeds_google_and_import() {
        let (root, state) = fixture("settings11");
        let db = state.db.as_deref().unwrap();

        // Settings GET: presence only, secrets never leave.
        let (st, v) = call(&state, "GET", "/api/settings", None);
        assert_eq!(st, 200);
        assert_eq!(v["smtp"]["hasPass"], false);
        assert!(v["smtp"].get("pass").is_none());
        assert!(v["matrix"].get("token").is_none());
        assert_eq!(v["matrix"]["hasToken"], false);
        assert_eq!(v["google"]["connected"], false);
        assert_eq!(v["calendar"]["configured"], false);
        assert!(v["calendar"].get("feedUrl").is_none());

        // POST a section; __KEEP__ preserves the stored secret.
        let (st, _) = call(
            &state,
            "POST",
            "/api/settings",
            Some(json!({ "section": "smtp", "values": {
                "host": "mail.example.com", "from": "me@example.com", "pass": "s3cret"
            }})),
        );
        assert_eq!(st, 200);
        let (st, v) = call(&state, "GET", "/api/settings", None);
        assert_eq!(st, 200);
        assert_eq!(v["smtp"]["hasPass"], true);
        assert_eq!(v["smtp"]["host"], "mail.example.com");
        assert!(!v.to_string().contains("s3cret"));
        let (st, _) = call(
            &state,
            "POST",
            "/api/settings",
            Some(json!({ "section": "smtp", "values": { "pass": "__KEEP__", "fromName": "Me" } })),
        );
        assert_eq!(st, 200);
        assert_eq!(settings(&state).string("smtp", "pass"), "s3cret");
        // Persisted to config.json.
        let saved = fs::read_to_string(state.config_path()).unwrap();
        assert!(saved.contains("mail.example.com"));
        // Unknown section.
        let (st, v) = call(
            &state,
            "POST",
            "/api/settings",
            Some(json!({ "section": "nope", "values": {} })),
        );
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "unknown settings section")
        );
        // Calendar feed URL stays secret; imap POST clears harvest caches.
        *state.sent_cache.lock().unwrap() = Some(crate::app::SentCache {
            at_ms: crate::db::now_millis(),
            contacts: vec![("X".into(), "x@example.com".into(), 1)],
        });
        let (st, _) = call(
            &state,
            "POST",
            "/api/settings",
            Some(json!({ "section": "calendar", "values": { "feedUrl": "https://x/secret.ics" } })),
        );
        assert_eq!(st, 200);
        let (_, v) = call(&state, "GET", "/api/settings", None);
        assert_eq!(v["calendar"]["configured"], true);
        assert!(!v.to_string().contains("secret.ics"));
        let (st, _) = call(
            &state,
            "POST",
            "/api/settings",
            Some(json!({ "section": "imap", "values": { "user": "me@example.com" } })),
        );
        assert_eq!(st, 200);
        assert!(state.sent_cache.lock().unwrap().is_none());

        // Relay email feed: participants resolve to contacts.
        let ada = add_contact(&state, "Ada", json!({ "email": "ada@example.com" }));
        let ada_id = ada["id"].as_str().unwrap().to_string();
        let conv = conv_of(&state, "Ben", "ben@example.com");
        let _ = conv;
        let ada_conv = db.dm_for(&ada_id).unwrap().id;
        db.insert_message(NewMessage {
            conversation_id: ada_conv.clone(),
            channel: "email".into(),
            direction: "in".into(),
            body: "hello feed".into(),
            subject: "Hi".into(),
            participants: Some(vec![ada_id.clone()]),
            created_at: Some("2026-12-20T12:00:00.000Z".into()),
            ..Default::default()
        })
        .unwrap();
        db.insert_message(NewMessage {
            conversation_id: ada_conv.clone(),
            channel: "email".into(),
            direction: "out".into(),
            body: "reply body".into(),
            subject: "Re: Hi".into(),
            participants: Some(vec![ada_id.clone()]),
            created_at: Some("2026-12-20T13:00:00.000Z".into()),
            ..Default::default()
        })
        .unwrap();
        // since in unix seconds.
        let (st, v) = call(
            &state,
            "GET",
            "/api/relay/emails?since=1766236800&limit=10",
            None,
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["emails"].as_array().unwrap().len(), 2);
        assert_eq!(v["emails"][0]["from"], "ada@example.com");
        assert_eq!(v["emails"][0]["from_name"], "Ada");
        assert_eq!(v["emails"][0]["to"], "me@example.com");
        assert_eq!(v["emails"][0]["snippet"], "hello feed");
        assert_eq!(v["emails"][0]["has_attachments"], false);
        assert_eq!(v["emails"][1]["from"], "me@example.com");
        assert_eq!(v["emails"][1]["from_name"], "me");
        assert_eq!(v["emails"][1]["to"], "ada@example.com");
        // Cursor past both; non-integer limit is the Bun datatype 500.
        let (_, v) = call(&state, "GET", "/api/relay/emails?since=9999999999", None);
        assert_eq!(v["emails"].as_array().unwrap().len(), 0);
        let (st, _) = call(&state, "GET", "/api/relay/emails?limit=2.5", None);
        assert_eq!(st, 500);

        // Notes feed.
        db.insert_notes_mail(
            "31",
            Some("<n1@example.com>"),
            Some("Note title"),
            Some("# markdown"),
            Some("me@example.com"),
            "2026-12-20T12:00:00.000Z",
        )
        .unwrap();
        let (st, v) = call(&state, "GET", "/api/relay/notes-emails", None);
        assert_eq!(st, 200);
        assert_eq!(v["emails"][0]["subject"], "Note title");
        assert_eq!(v["emails"][0]["body"], "# markdown");
        assert_eq!(v["emails"][0]["message_id"], "<n1@example.com>");

        // Google: redirect URI from Host, auth gate, callback denial,
        // contacts not-connected mapping, disconnect.
        let resp = call_raw(&state, "GET", "/api/google/redirect-uri", None);
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(
            v["redirect_uri"],
            "http://localhost:3006/api/google/callback"
        );
        let (st, v) = call(&state, "GET", "/api/google/auth", None);
        assert_eq!(st, 400);
        assert!(v["error"].as_str().unwrap().contains("client ID"));
        set_setting(&state, "google", "clientId", json!("cid-123"));
        let resp = call_raw(&state, "GET", "/api/google/auth", None);
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert!(v["url"]
            .as_str()
            .unwrap()
            .starts_with("https://accounts.google.com/"));
        assert!(v["url"].as_str().unwrap().contains("cid-123"));
        let resp = call_raw(
            &state,
            "GET",
            "/api/google/callback?error=access_denied",
            None,
        );
        assert_eq!(resp.status, 302);
        assert!(resp
            .headers
            .iter()
            .any(|(k, val)| k == "Location" && val == "/?google=denied#/settings"));
        let resp = call_raw(&state, "GET", "/api/google/callback", None);
        assert_eq!(resp.status, 302);
        let (st, v) = call(&state, "GET", "/api/google/contacts", None);
        assert_eq!(st, 502);
        assert_eq!(v["notConnected"], false);
        assert!(v["error"].as_str().unwrap().contains("OAuth client"));
        set_setting(&state, "google", "refreshToken", json!("refresh-xyz"));
        set_setting(&state, "google", "email", json!("me@gmail.com"));
        let (st, _) = call(&state, "POST", "/api/google/disconnect", None);
        assert_eq!(st, 200);
        assert_eq!(settings(&state).string("google", "refreshToken"), "");
        assert_eq!(settings(&state).string("google", "email"), "");

        // Import contacts: dedupe by email / name / GV, cap reporting.
        let (st, v) = call(
            &state,
            "POST",
            "/api/import-contacts",
            Some(json!({ "contacts": [
                { "name": "Cara", "email": "cara@example.com" },
                { "name": "Ada Clone", "email": "ADA@example.com" },
                { "name": "Ben" },
                { "name": "", "gv_number": "+1 (513) 967-2841" },
                { "name": "", "email": "", "gv_number": "" }
            ]})),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["imported"], 2);
        assert_eq!(v["skipped"], 2);
        assert_eq!(v["capped"], false);
        let (_, v) = call(&state, "GET", "/api/contacts", None);
        assert_eq!(v["contacts"].as_array().unwrap().len(), 4);

        // Harvest routes: unconfigured gate, then cache-served answers.
        let (st, v) = call(&state, "GET", "/api/recent-sms", None);
        assert_eq!(
            (st, v["error"].as_str().unwrap()),
            (400, "Add your mail account in Settings first.")
        );
        set_setting(&state, "imap", "host", json!("imap.example.com"));
        *state.sms_cache.lock().unwrap() = Some(crate::app::SmsCache {
            at_ms: crate::db::now_millis(),
            conversations: vec![crate::app::SmsConversation {
                number: "5139672841".into(),
                name: "Cara".into(),
                count: 3,
                last_date: "2026-12-24".into(),
                reply_to: Some((
                    "<gv1@google.com>".into(),
                    "cara@txt.voice.google.com".into(),
                    "New text".into(),
                )),
            }],
            scanned: 42,
        });
        let (st, v) = call(&state, "GET", "/api/recent-sms", None);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["scanned"], 42);
        assert_eq!(
            v["conversations"][0]["replyTo"]["messageId"],
            "<gv1@google.com>"
        );
        // The imported GV contact cross-references by number.
        assert!(v["conversations"][0]["contact"]["id"].is_string());
        *state.sent_cache.lock().unwrap() = Some(crate::app::SentCache {
            at_ms: crate::db::now_millis(),
            contacts: vec![("Dee".into(), "dee@example.com".into(), 7)],
        });
        let (st, v) = call(&state, "GET", "/api/sent-contacts", None);
        assert_eq!(st, 200);
        assert_eq!(v["contacts"][0]["email"], "dee@example.com");
        assert_eq!(v["contacts"][0]["count"], 7);

        // Settings test: unknown service, google 500, smtp stub OK,
        // matrix stub whoami (persists userId) + rooms.
        let (st, v) = call(
            &state,
            "POST",
            "/api/settings/test",
            Some(json!({ "service": "nope" })),
        );
        assert_eq!((st, v["error"].as_str().unwrap()), (400, "unknown service"));
        let (st, v) = call(
            &state,
            "POST",
            "/api/settings/test",
            Some(json!({ "service": "google" })),
        );
        assert_eq!(st, 500);
        assert!(v["error"].as_str().unwrap().contains("OAuth client"));
        let (port, _rx) = smtp_stub(1);
        smtp_settings(&state, port);
        let (st, v) = call(
            &state,
            "POST",
            "/api/settings/test",
            Some(json!({ "service": "smtp" })),
        );
        assert_eq!((st, v["ok"].clone()), (200, json!(true)));
        let whoami = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 25\r\n\r\n{\"user_id\":\"@me:example\"}";
        let rooms = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 34\r\n\r\n{\"joined_rooms\":[\"!room:example\"]}";
        let name = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\n\r\n{\"name\":\"Ada DM\"}";
        let (port, _rx) = http_stub_seq(vec![whoami, rooms, name]);
        set_setting(
            &state,
            "matrix",
            "homeserver",
            json!(format!("http://127.0.0.1:{port}")),
        );
        set_setting(&state, "matrix", "token", json!("tok-123"));
        let (st, v) = call(
            &state,
            "POST",
            "/api/settings/test",
            Some(json!({ "service": "matrix" })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["userId"], "@me:example");
        assert_eq!(settings(&state).string("matrix", "userId"), "@me:example");
        let (st, v) = call(&state, "GET", "/api/matrix/rooms", None);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["rooms"][0]["id"], "!room:example");
        assert_eq!(v["rooms"][0]["name"], "Ada DM");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commitments_decisions_suggestions_nudges_routes() {
        let (root, state) = fixture("commit11");
        let conv = conv_of(&state, "Ada", "ada@example.com");

        // Manual commitment + list/due/nudge/patch/delete.
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/commitments"),
            Some(json!({ "text": "Send the draft", "due_date": "2020-01-01" })),
        );
        assert_eq!(st, 201, "{v}");
        let cid = v["commitment"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["commitment"]["owner"], "me");
        assert_eq!(v["commitment"]["source"], "manual");
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/commitments"),
            Some(json!({ "text": "  " })),
        );
        assert_eq!(st, 400);
        assert!(v["error"].as_str().unwrap().contains("some text"));
        let (st, _) = call(&state, "GET", "/api/conversations/ghost/commitments", None);
        assert_eq!(st, 404);
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/commitments?q=draft&status=open"),
            None,
        );
        assert_eq!(v["commitments"].as_array().unwrap().len(), 1);
        let (_, v) = call(&state, "GET", "/api/commitments/due", None);
        assert_eq!(v["commitments"].as_array().unwrap().len(), 1);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/commitments/{cid}/nudge"),
            None,
        );
        assert_eq!(st, 200);
        assert!(!v["commitment"]["last_nudged_at"]
            .as_str()
            .unwrap()
            .is_empty());
        let (_, v) = call(&state, "GET", "/api/commitments/due", None);
        assert_eq!(v["commitments"].as_array().unwrap().len(), 0);
        let (_, v) = call(&state, "GET", "/api/commitments/all?q=send", None);
        assert_eq!(v["commitments"].as_array().unwrap().len(), 1);
        assert!(v["commitments"][0]["conversation_title"].is_string());
        let (st, v) = call(
            &state,
            "PATCH",
            &format!("/api/commitments/{cid}"),
            Some(json!({ "status": "done", "text": "Send the final draft" })),
        );
        assert_eq!(st, 200);
        assert_eq!(v["commitment"]["status"], "done");
        let (st, _) = call(
            &state,
            "PATCH",
            "/api/commitments/ghost",
            Some(json!({ "status": "done" })),
        );
        assert_eq!(st, 404);

        // Decisions.
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/conversations/{conv}/decisions"),
            Some(json!({ "text": "Ship on Friday", "participants": ["me"] })),
        );
        assert_eq!(st, 201, "{v}");
        let did = v["decision"]["id"].as_str().unwrap().to_string();
        let (_, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/decisions"),
            None,
        );
        assert_eq!(v["decisions"].as_array().unwrap().len(), 1);
        let (_, v) = call(&state, "GET", "/api/decisions/all?q=ship", None);
        assert_eq!(v["decisions"].as_array().unwrap().len(), 1);
        let (st, v) = call(
            &state,
            "PATCH",
            &format!("/api/decisions/{did}"),
            Some(json!({ "text": "Ship on Monday" })),
        );
        assert_eq!(st, 200);
        assert_eq!(v["decision"]["text"], "Ship on Monday");

        // Exports: JSON pretty + CSV with disposition headers.
        let resp = call_raw(&state, "GET", "/api/commitments/export", None);
        assert_eq!(resp.status, 200);
        assert!(resp.headers.iter().any(|(k, val)| {
            k == "Content-Disposition" && val.contains("relay-commitments.json")
        }));
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["commitments"].as_array().unwrap().len(), 1);
        assert!(v.get("language_patterns").is_some());
        let resp = call_raw(&state, "GET", "/api/decisions/export?format=csv", None);
        assert!(resp
            .headers
            .iter()
            .any(|(k, val)| k == "Content-Type" && val == "text/csv"));
        assert!(String::from_utf8_lossy(&resp.body).contains("Ship on Monday"));

        // Suggestions: seed two rows, confirm one, dismiss the other.
        let db = state.db.as_deref().unwrap();
        let msg = db
            .insert_message(NewMessage {
                conversation_id: conv.clone(),
                channel: "email".into(),
                direction: "out".into(),
                body: "I will send the report tomorrow".into(),
                ..Default::default()
            })
            .unwrap();
        for (sid, class) in [("sug-1", "commitment"), ("sug-2", "decision")] {
            db.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO suggestions (id, conversation_id, message_id, class, reason, \
                     due_date, due_time, created_at) VALUES (?, ?, ?, ?, 'because', '', '', ?)",
                    rusqlite::params![sid, conv, msg.id, class, crate::db::now_iso()],
                )?;
                Ok(())
            })
            .unwrap();
        }
        let (st, v) = call(
            &state,
            "GET",
            &format!("/api/conversations/{conv}/suggestions"),
            None,
        );
        assert_eq!(st, 200);
        assert_eq!(v["suggestions"].as_array().unwrap().len(), 2);
        let (st, v) = call(
            &state,
            "POST",
            "/api/suggestions/sug-1/confirm",
            Some(json!({ "text": "Send the report" })),
        );
        assert_eq!(st, 201, "{v}");
        assert_eq!(v["record"]["text"], "Send the report");
        let (st, v) = call(&state, "POST", "/api/suggestions/sug-2/dismiss", None);
        assert_eq!((st, v["ok"].clone()), (200, json!(true)));
        let (st, _) = call(
            &state,
            "POST",
            "/api/suggestions/ghost/confirm",
            Some(json!({})),
        );
        assert_eq!(st, 404);

        // Nudges list + action error mapping.
        let (st, v) = call(&state, "GET", "/api/nudges", None);
        assert_eq!(st, 200);
        assert!(v["nudges"].is_array());
        let (st, _) = call(
            &state,
            "POST",
            "/api/nudges/stale%3Aghost/snooze",
            Some(json!({ "days": 3 })),
        );
        assert_eq!(st, 404);
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/nudges/stale%3A{conv}/snooze"),
            Some(json!({ "days": 99 })),
        );
        assert_eq!(st, 400);
        assert!(v["error"].as_str().unwrap().contains("Snooze"));
        let (st, v) = call(
            &state,
            "POST",
            &format!("/api/nudges/stale%3A{conv}/snooze"),
            Some(json!({ "days": 3 })),
        );
        assert_eq!(st, 200, "{v}");
        assert!(v["state"]["snoozed_until"].as_i64().unwrap() > 0);

        // Deletes + 404s.
        let (st, _) = call(&state, "DELETE", &format!("/api/commitments/{cid}"), None);
        assert_eq!(st, 200);
        let (st, _) = call(&state, "DELETE", &format!("/api/commitments/{cid}"), None);
        assert_eq!(st, 404);
        let (st, _) = call(&state, "DELETE", &format!("/api/decisions/{did}"), None);
        assert_eq!(st, 200);
        let _ = fs::remove_dir_all(&root);
    }

    /// Stub IMAP: `handler(cmd, current_mailbox)` -> response with
    /// `{tag}` substituted. Tracks SELECT/EXAMINE per connection.
    fn imap_stub<F>(conns: usize, handler: F) -> u16
    where
        F: Fn(&str, &str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handler = std::sync::Arc::new(handler);
        thread::spawn(move || {
            for _ in 0..conns {
                let Ok((sock, _)) = listener.accept() else {
                    return;
                };
                sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
                    .ok();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut writer = sock;
                let _ = writer.write_all(b"* OK fake-imap ready\r\n");
                let mut mailbox = String::new();
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let line = line.trim_end_matches("\r\n").to_string();
                    let mut split = line.splitn(2, ' ');
                    let tag = split.next().unwrap_or("").to_string();
                    let cmd = split.next().unwrap_or("").to_string();
                    let up = cmd.to_ascii_uppercase();
                    if up.starts_with("LOGOUT") {
                        let _ = writer
                            .write_all(format!("* BYE bye\r\n{tag} OK logged out\r\n").as_bytes());
                        break;
                    }
                    if up.starts_with("SELECT ") || up.starts_with("EXAMINE ") {
                        mailbox = cmd
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("")
                            .trim_matches('"')
                            .to_string();
                    }
                    let resp = handler(&cmd, &mailbox).replace("{tag}", &tag);
                    if writer.write_all(resp.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        port
    }

    fn env_line(
        uid: &str,
        subject: &str,
        from: (&str, &str, &str),
        to: &[(&str, &str)],
        mid: &str,
    ) -> String {
        let addr =
            |name: &str, mbox: &str, host: &str| format!("(\"{name}\" NIL \"{mbox}\" \"{host}\")");
        let to_list = if to.is_empty() {
            "NIL".to_string()
        } else {
            format!(
                "({})",
                to.iter()
                    .map(|(m, h)| addr(" ", m, h))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        format!(
            "* 1 FETCH (UID {uid} INTERNALDATE \"17-Sep-2026 12:00:00 +0000\" ENVELOPE \
             (\"Wed, 17 Sep 2026 12:00:00 +0000\" \"{subject}\" ({}) NIL NIL {to_list} NIL NIL NIL \"{mid}\"))\r\n",
            addr(from.0, from.1, from.2)
        )
    }

    fn text_line(uid: &str, text: &str) -> String {
        format!(
            "* 1 FETCH (UID {uid} BODY[TEXT] {{{}}}\r\n{text}\r\n)\r\n",
            text.len()
        )
    }

    fn plain_imap_cfg(port: u16) -> ImapConfig {
        ImapConfig {
            host: "127.0.0.1".into(),
            port,
            user: "me@example.com".into(),
            pass: "hunter2".into(),
            secure: false,
            notes_folder: "Notes".into(),
        }
    }

    #[test]
    fn poll_loops_over_stub_imap_and_matrix() {
        let (root, state) = fixture("poll11");
        let db = state.db.as_deref().unwrap();
        add_contact(
            &state,
            "Ada",
            json!({ "email": "ada@example.com", "matrix_room_id": "!ada:example" }),
        );
        add_contact(&state, "Ben", json!({ "email": "ben@example.com" }));
        add_contact(&state, "Cara", json!({ "gv_number": "5139672841" }));
        set_setting(&state, "imap", "host", json!("127.0.0.1"));
        set_setting(&state, "imap", "user", json!("me@example.com"));
        set_setting(&state, "smtp", "from", json!("me@example.com"));

        let ics = "BEGIN:VCALENDAR\r\nBEGIN:VEVENT\r\nUID:meet1@t\r\nDTSTART:20261226T170000Z\r\nDTEND:20261226T180000Z\r\nSUMMARY:Team lunch\r\nORGANIZER:mailto:ada@example.com\r\nEND:VEVENT\r\nEND:VCALENDAR";
        let raw11 = format!(
            "From: Ada <ada@example.com>\r\nContent-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n\
             --b1\r\nContent-Type: text/plain\r\n\r\nhello group\r\n\
             --b1\r\nContent-Type: text/plain; name=\"note.txt\"\r\nContent-Disposition: attachment; filename=\"note.txt\"\r\n\r\nfile bytes\r\n\
             --b1\r\nContent-Type: text/calendar; name=\"invite.ics\"\r\nContent-Disposition: attachment; filename=\"invite.ics\"\r\n\r\n{ics}\r\n--b1--\r\n"
        );
        let handler = move |cmd: &str, mailbox: &str| -> String {
            let up = cmd.to_ascii_uppercase();
            if up.starts_with("LOGIN") {
                "{tag} OK logged in\r\n".into()
            } else if up.starts_with("SELECT") || up.starts_with("EXAMINE") {
                "* 4 EXISTS\r\n{tag} OK selected\r\n".into()
            } else if up.starts_with("LIST") {
                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"Sent\"\r\n{tag} OK listed\r\n".into()
            } else if up.contains("SEARCH UNSEEN") {
                if mailbox == "Notes" {
                    "* SEARCH 31\r\n{tag} OK searched\r\n".into()
                } else {
                    "* SEARCH 11 12 13 14\r\n{tag} OK searched\r\n".into()
                }
            } else if up.contains("SEARCH SINCE") {
                "* SEARCH 21\r\n{tag} OK searched\r\n".into()
            } else if up.contains("SEARCH UID") {
                "* SEARCH\r\n{tag} OK searched\r\n".into()
            } else if up.contains("ENVELOPE") {
                let mut s = String::new();
                if cmd.contains("11") {
                    s += &env_line(
                        "11",
                        "Lunch",
                        ("Ada", "ada", "example.com"),
                        &[("me", "example.com"), ("ben", "example.com")],
                        "<m11@example.com>",
                    );
                }
                if cmd.contains("12") {
                    s += &env_line(
                        "12",
                        "New text message from Cara (513) 967-2841",
                        (
                            "Cara (SMS)",
                            "12014720451.15139672841.TOK",
                            "txt.voice.google.com",
                        ),
                        &[("me", "example.com")],
                        "<m12@google.com>",
                    );
                }
                if cmd.contains("13") {
                    s += &env_line(
                        "13",
                        "New missed call from Cara.",
                        ("Google Voice", "voice-noreply", "google.com"),
                        &[("me", "example.com")],
                        "<m13@google.com>",
                    );
                }
                if cmd.contains("14") {
                    s += &env_line(
                        "14",
                        "Spam",
                        ("Stranger", "stranger", "example.com"),
                        &[("me", "example.com")],
                        "<m14@example.com>",
                    );
                }
                if cmd.contains("21") {
                    s += &env_line(
                        "21",
                        "Sent hello",
                        ("Me", "me", "example.com"),
                        &[("ada", "example.com")],
                        "<m21@example.com>",
                    );
                }
                if cmd.contains("31") {
                    s += &env_line(
                        "31",
                        "Note title",
                        ("Me", "me", "example.com"),
                        &[("me", "example.com")],
                        "<n31@example.com>",
                    );
                }
                s + "{tag} OK envelopes\r\n"
            } else if up.contains("BODY.PEEK[TEXT]") {
                let mut s = String::new();
                if cmd.contains("11") {
                    s += &text_line("11", "Content-Type: text/plain\r\n\r\nhello group\n\nOn Tue, Sep 15, 2026 at 9:17 PM Ben <ben@example.com> wrote:\n> old");
                }
                if cmd.contains("12") {
                    s += &text_line("12", "Content-Type: text/plain\r\n\r\nhey cara\n\nTo respond to this text message, reply to this email.");
                }
                if cmd.contains("13") {
                    s += &text_line("13", "Content-Type: text/plain\r\n\r\nYou missed a call from Cara (513) 967-2841.");
                }
                if cmd.contains("14") {
                    s += &text_line("14", "Content-Type: text/plain\r\n\r\nbuy stuff");
                }
                if cmd.contains("21") {
                    s += &text_line("21", "Content-Type: text/plain\r\n\r\nsent from my phone");
                }
                if cmd.contains("31") {
                    s += &text_line("31", "Content-Type: text/plain\r\n\r\n# note body");
                }
                s + "{tag} OK text\r\n"
            } else if up.contains("HEADER.FIELDS") {
                "{tag} OK hdrs\r\n".into()
            } else if up.contains("RFC822.SIZE") {
                let uid = cmd.split_whitespace().nth(2).unwrap_or("11");
                format!("* 1 FETCH (UID {uid} RFC822.SIZE 1000)\r\n{{tag}} OK size\r\n")
            } else if up.contains("BODY.PEEK[]") {
                if cmd.contains(" 11 ") {
                    format!(
                        "* 1 FETCH (UID 11 BODY[] {{{}}}\r\n{raw11}\r\n)\r\n{{tag}} OK body\r\n",
                        raw11.len()
                    )
                } else {
                    let uid = cmd.split_whitespace().nth(2).unwrap_or("21");
                    let raw = "From: me@example.com\r\n\r\nplain sent mail";
                    format!(
                        "* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{raw}\r\n)\r\n{{tag}} OK body\r\n",
                        raw.len()
                    )
                }
            } else if up.contains("UID STORE") {
                "{tag} OK stored\r\n".into()
            } else {
                "{tag} BAD unknown\r\n".into()
            }
        };
        // fetch_unseen + attachments + sent-mail (list/examine/search/
        // envelopes/text/attachments) + notes x2 + sent again.
        let port = imap_stub(8, handler);
        let cfg = plain_imap_cfg(port);
        let s = settings(&state);

        poll_mail_inner(&state, db, &s, &cfg).unwrap();
        // Group thread for Ada+Ben email, quote-stripped, with files+ics.
        let groups: Vec<_> = db
            .list_conversations(true)
            .unwrap()
            .into_iter()
            .filter(|c| c.conversation.is_group != 0)
            .collect();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].conversation.name, "Ada & Ben");
        let msgs = db
            .list_messages(&groups[0].conversation.id, 10, None)
            .unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].channel, "email");
        assert_eq!(msgs[0].body, "hello group");
        let atts = db
            .list_attachments_for_messages(std::slice::from_ref(&msgs[0].id))
            .unwrap();
        assert_eq!(atts.len(), 2);
        let appts = db.list_appointments(&groups[0].conversation.id).unwrap();
        assert_eq!(appts.len(), 1);
        assert_eq!(appts[0].title, "Team lunch");
        assert_eq!(appts[0].status, "received");
        // Cara SMS + missed call in her DM; GV reply recorded.
        let cara = db
            .list_contacts()
            .unwrap()
            .into_iter()
            .find(|c| c.name == "Cara")
            .unwrap();
        let cara_conv = db.dm_for(&cara.id).unwrap().id;
        let msgs = db.list_messages(&cara_conv, 10, None).unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(msgs
            .iter()
            .any(|m| m.body == "hey cara" && m.channel == "sms"));
        assert!(msgs.iter().any(|m| m.body == "📞 Missed call from Cara"));
        assert!(db
            .kv_get("gv:reply:5139672841")
            .unwrap()
            .contains("<m12@google.com>"));
        // Stranger mail skipped entirely.
        assert!(!db.has_external_id("mail:14").unwrap());

        // Sent-mail import + watermark; second run is a no-op.
        poll_sent_mail(&state, db, &cfg).unwrap();
        assert_eq!(db.kv_get("imap:sent:box").unwrap(), "Sent");
        assert_eq!(db.kv_get("imap:sent:lastuid").unwrap(), "21");
        let ada = db
            .list_contacts()
            .unwrap()
            .into_iter()
            .find(|c| c.name == "Ada")
            .unwrap();
        let ada_conv = db.dm_for(&ada.id).unwrap().id;
        let msgs = db.list_messages(&ada_conv, 10, None).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].direction, "out");
        assert_eq!(msgs[0].body, "sent from my phone");
        assert_eq!(msgs[0].status, "sent");
        poll_sent_mail(&state, db, &cfg).unwrap();
        assert_eq!(db.list_messages(&ada_conv, 10, None).unwrap().len(), 1);

        // Notes folder harvest + uid dedupe.
        poll_notes_folder_inner(db, &cfg, "Notes");
        let notes = db.list_notes_mail("1970-01-01T00:00:00.000Z", 10).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].subject, "Note title");
        assert_eq!(notes[0].body, "# note body");
        poll_notes_folder_inner(db, &cfg, "Notes");
        assert_eq!(
            db.list_notes_mail("1970-01-01T00:00:00.000Z", 10)
                .unwrap()
                .len(),
            1
        );

        // Matrix poll: preset since (not first), own echo + unknown
        // room skipped, batch token advanced.
        db.kv_set("matrix_since", "s1").unwrap();
        let sync_body = json!({
            "next_batch": "s2",
            "rooms": { "join": {
                "!ada:example": { "timeline": { "events": [
                    { "type": "m.room.message", "event_id": "$e1", "sender": "@ada:example",
                      "origin_server_ts": 1766000000000i64, "content": { "msgtype": "m.text", "body": "hi matrix" } },
                    { "type": "m.room.message", "event_id": "$e2", "sender": "@me:example",
                      "origin_server_ts": 1766000001000i64, "content": { "msgtype": "m.text", "body": "own echo" } }
                ]}},
                "!unknown:example": { "timeline": { "events": [
                    { "type": "m.room.message", "event_id": "$e3", "sender": "@x:example",
                      "origin_server_ts": 1766000002000i64, "content": { "msgtype": "m.text", "body": "skip me" } }
                ]}}
            }}
        })
        .to_string();
        let reply: &'static str = Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{sync_body}",
                sync_body.len()
            )
            .into_boxed_str(),
        );
        let (port, _rx) = http_stub(reply);
        set_setting(
            &state,
            "matrix",
            "homeserver",
            json!(format!("http://127.0.0.1:{port}")),
        );
        set_setting(&state, "matrix", "token", json!("tok-123"));
        set_setting(&state, "matrix", "userId", json!("@me:example"));
        poll_matrix_once(&state);
        assert_eq!(db.kv_get("matrix_since").unwrap(), "s2");
        let msgs = db.list_messages(&ada_conv, 10, None).unwrap();
        assert!(msgs
            .iter()
            .any(|m| m.channel == "matrix" && m.body == "hi matrix"));
        assert!(!msgs.iter().any(|m| m.body == "own echo"));
        assert!(state.last_poll.lock().unwrap().matrix.is_some());

        // Manual poll route with nothing configured: sweeps only.
        let (root2, state2) = fixture("pollroute11");
        let (st, v) = call(&state2, "POST", "/api/poll", None);
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["ok"], true);
        assert!(v["lastPoll"].is_object());
        let _ = fs::remove_dir_all(&root2);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn migrate_participants_and_boot_sweeps() {
        let (root, state) = fixture("migrate11");
        let db = state.db.as_deref().unwrap();
        let ada = add_contact(&state, "Ada", json!({ "email": "ada@example.com" }));
        add_contact(&state, "Ben", json!({ "email": "ben@example.com" }));
        let ada_conv = db.dm_for(ada["id"].as_str().unwrap()).unwrap().id;
        set_setting(&state, "imap", "host", json!("127.0.0.1"));
        set_setting(&state, "imap", "user", json!("me@example.com"));
        set_setting(&state, "smtp", "from", json!("me@example.com"));
        // Old mail: no participants recorded, sitting in Ada's DM.
        let old = db
            .insert_message(NewMessage {
                conversation_id: ada_conv.clone(),
                channel: "email".into(),
                direction: "in".into(),
                body: "old group mail".into(),
                subject: "Old".into(),
                message_id: Some("<old@example.com>".into()),
                participants: Some(vec![]),
                ..Default::default()
            })
            .unwrap();
        // insert_message writes "[]" for empty participants; blank it
        // to the pre-participants shape too (both are stale).
        db.with_conn(|conn| {
            conn.execute(
                "UPDATE messages SET participants = '' WHERE id = ?",
                rusqlite::params![old.id],
            )?;
            Ok(())
        })
        .unwrap();

        let handler = |cmd: &str, _mailbox: &str| -> String {
            let up = cmd.to_ascii_uppercase();
            if up.starts_with("LOGIN") {
                "{tag} OK logged in\r\n".into()
            } else if up.starts_with("SELECT") || up.starts_with("EXAMINE") {
                "* 1 EXISTS\r\n{tag} OK selected\r\n".into()
            } else if up.starts_with("LIST") {
                "* LIST (\\HasNoChildren) \"/\" \"Sent\"\r\n{tag} OK listed\r\n".into()
            } else if up.contains("SEARCH HEADER") {
                "* SEARCH 41\r\n{tag} OK searched\r\n".into()
            } else if up.contains("ENVELOPE") {
                env_line(
                    "41",
                    "Old",
                    ("Ada", "ada", "example.com"),
                    &[("me", "example.com"), ("ben", "example.com")],
                    "<old@example.com>",
                ) + "{tag} OK envelopes\r\n"
            } else {
                "{tag} BAD unknown\r\n".into()
            }
        };
        let port = imap_stub(2, handler);
        let cfg = plain_imap_cfg(port);

        // Dry run: counts + would-be group preview, nothing written.
        let stats = migrate_message_participants(&state, true, &cfg).unwrap();
        assert_eq!(stats["scanned"], 1);
        assert_eq!(stats["enriched"], 1);
        assert_eq!(stats["moved"], 1);
        assert_eq!(stats["unresolved"], 0);
        assert_eq!(stats["groups"][0]["id"], "new");
        assert_eq!(stats["groups"][0]["name"], "Ada & Ben (new)");
        assert_eq!(
            db.get_message(&old.id).unwrap().unwrap().conversation_id,
            ada_conv
        );

        // Real run: participants backfilled, mail re-threaded.
        let stats = migrate_message_participants(&state, false, &cfg).unwrap();
        assert_eq!(stats["moved"], 1);
        let moved_msg = db.get_message(&old.id).unwrap().unwrap();
        assert_ne!(moved_msg.conversation_id, ada_conv);
        let parts: Value = serde_json::from_str(&moved_msg.participants).unwrap();
        assert_eq!(parts.as_array().unwrap().len(), 2);
        let group = db
            .get_conversation(&moved_msg.conversation_id)
            .unwrap()
            .unwrap();
        assert_eq!(group.name, "Ada & Ben");
        assert_eq!(group.is_group, 1);

        // Route shape (no IMAP reachable now — phase 1 unresolved is
        // fine, nothing stale remains).
        let (st, v) = call(
            &state,
            "POST",
            "/api/migrate-participants",
            Some(json!({ "dry_run": true })),
        );
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["ok"], true);
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["scanned"], 0);

        // Boot sweeps: GV footer scrub + quote strip (IMAP repair
        // needs a configured mailbox; unset it first).
        set_setting(&state, "imap", "host", json!(""));
        let sms = db
            .insert_message(NewMessage {
                conversation_id: ada_conv.clone(),
                channel: "sms".into(),
                direction: "in".into(),
                body: "hey\n\nTo respond to this text message, reply to this email. YOUR ACCOUNT <https://voice.google.com>".into(),
                ..Default::default()
            })
            .unwrap();
        let mail = db
            .insert_message(NewMessage {
                conversation_id: ada_conv.clone(),
                channel: "email".into(),
                direction: "in".into(),
                body:
                    "fresh\n\nOn Tue, Sep 15, 2026 at 9:17 PM Ben <ben@example.com> wrote:\n> old"
                        .into(),
                ..Default::default()
            })
            .unwrap();
        boot_sweeps(&state);
        assert_eq!(db.get_message(&sms.id).unwrap().unwrap().body, "hey");
        assert_eq!(db.get_message(&mail.id).unwrap().unwrap().body, "fresh");
        let _ = fs::remove_dir_all(&root);
    }
}

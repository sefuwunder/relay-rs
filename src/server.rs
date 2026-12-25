//! Server routes I+II (units 9–10): contacts, Greenroom staged contacts,
//! conversations/groups, messages (send/retry/read/seed-email),
//! appointments/diary, calendar-feed sync/import, invite
//! status/remove/RSVP, shared files + attachment download, and the
//! sending helpers they share — port of the corresponding sections of
//! `src/server.ts`, behavior-verbatim (error strings, status codes, JSON
//! fields, caps). Later units add the remaining routes in TS order.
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

use crate::app::AppState;
use crate::calfeed::{fetch_ical_feed, preview_from_feed_text};
use crate::commitments::track_message;
use crate::config::Settings;
use crate::db::{
    is_staged_member_id, norm_gv_digits, Contact, ContactPatch, Conversation, Db, DbError, Message,
    NewAppointment, NewContact, NewMessage, NewStagedContact, StagedContact, MAX_PEOPLE,
    MAX_STAGED,
};
use crate::fetch::{fetch, js_number, js_string, js_string_or_empty, js_truthy, FetchErrorKind};
use crate::http::{Request, Response};
use crate::ical::{build_ics, new_event_uid, BuildIcsOpts};
use crate::imap::{latest_email_with, latest_gv_forward, ImapConfig, ImapError};
use crate::matrix::{matrix_send, MatrixConfig, MatrixError};
use crate::smtp::{
    gv_gateway_address, new_message_id, send_mail, MailAttachment, SendMailOpts, SmtpConfig,
    SmtpError,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

// ---------- errors (`errMsg` / `atErr`) ----------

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
    state.settings.read().expect("settings lock").clone()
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
        let mut s = state.settings.write().expect("settings lock");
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
}

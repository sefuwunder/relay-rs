//! Persistence: SQLite via rusqlite (bundled), port of `src/db.ts`.
//!
//! Same schema, same migrations, same file (`./data/relay.db`, WAL) — the
//! Rust binary opens the Bun app's existing database with no migration of
//! data. Contacts and conversations are the user's private data; the DB
//! lives in gitignored `./data` and is never pushed.
//!
//! The TS module is a singleton over one connection; here `Db` wraps the
//! connection in a mutex (the HTTP server is thread-per-connection), which
//! also serializes writers the way Bun's single thread did.

use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PEOPLE: i64 = 8;
/// Greenroom: staged people do NOT count against MAX_PEOPLE, chat 1:1 only.
pub const MAX_STAGED: i64 = 32;
pub const STAGE_DAYS: i64 = 14;

pub fn staged_member_id(id: &str) -> String {
    format!("staged:{id}")
}
pub fn is_staged_member_id(id: &str) -> bool {
    id.starts_with("staged:")
}

#[derive(Debug)]
pub struct DbError(pub String);

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for DbError {}
impl From<rusqlite::Error> for DbError {
    fn from(e: rusqlite::Error) -> Self {
        DbError(e.to_string())
    }
}
impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, DbError>;

fn err<T>(msg: impl Into<String>) -> Result<T> {
    Err(DbError(msg.into()))
}

// ---------- time / ids ----------

pub fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `new Date(ms).toISOString()` — `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub fn iso_from_millis(ms: i64) -> String {
    let days = ms.div_euclid(86_400_000);
    let day_ms = ms.rem_euclid(86_400_000);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        year,
        m,
        d,
        day_ms / 3_600_000,
        (day_ms % 3_600_000) / 60_000,
        (day_ms % 60_000) / 1000,
        day_ms % 1000
    )
}

/// `new Date().toISOString()`.
pub fn now_iso() -> String {
    iso_from_millis(now_millis())
}

/// `crypto.randomUUID()` — UUIDv4 from /dev/urandom.
pub fn uid() -> String {
    let mut b = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut b)
        })
        .is_ok();
    if !filled {
        // Fallback entropy: time + pid + a process counter, xorshifted.
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let mut x = (now_millis() as u64)
            ^ ((std::process::id() as u64) << 32)
            ^ COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
        for byte in b.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *byte = x as u8;
        }
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12],
        b[13], b[14], b[15]
    )
}

/// JS `String.slice(0, n)` (UTF-16 code units; chars are close enough for
/// the caps this is used for).
fn js_slice(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

// ---------- row types ----------

fn ser_cadence<S: serde::Serializer>(
    v: &Option<Option<i64>>,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    match v {
        // Outer None = field absent (staged pseudo-contact); skipped by
        // skip_serializing_if. Some(None) = cadence_days: null (never).
        Some(inner) => inner.serialize(s),
        None => s.serialize_none(),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Contact {
    pub id: String,
    pub name: String,
    pub email: String,
    pub gv_number: String,
    pub matrix_id: String,
    pub matrix_room_id: String,
    pub color: String,
    pub notes: String,
    /// Custom avatar data URL; falls back to Gravatar when empty.
    pub photo: String,
    /// "person" (default) or "agent".
    pub kind: String,
    /// Agent endpoint URL; "" for people. Never leaves the server in API
    /// responses (the routes strip it; presence booleans only).
    pub agent_url: String,
    /// Secret sent as X-Agent-Secret; "" when unset. Same stripping rule.
    pub agent_secret: String,
    pub archived: i64,
    /// Days of thread silence before a "quiet lately" nudge; null = never.
    /// Outer None only on staged pseudo-contacts, whose TS object omits
    /// the field entirely.
    #[serde(
        serialize_with = "ser_cadence",
        skip_serializing_if = "Option::is_none"
    )]
    pub cadence_days: Option<Option<i64>>,
    pub created_at: String,
}

impl Contact {
    pub fn cadence(&self) -> Option<i64> {
        self.cadence_days.flatten()
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct StagedContact {
    pub id: String,
    pub name: String,
    /// 'email' | 'sms' | 'matrix'
    pub channel: String,
    /// Email address, 10-digit phone, or Matrix user id — per channel.
    pub handle: String,
    pub met_at: i64,
    pub met_where: String,
    pub met_about: String,
    pub notes: String,
    pub expires_at: i64,
    pub extended: i64,
    /// staged | promoted | released | expired
    pub status: String,
    pub replied: i64,
    pub created_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Conversation {
    pub id: String,
    pub name: String,
    pub is_group: i64,
    pub matrix_room_id: String,
    pub last_read_at: String,
    /// Absent on the object dmFor/createGroup/stagedDmFor return in TS
    /// (they construct it before the column existed); present from the DB.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<i64>,
    pub created_at: String,
}

impl Conversation {
    pub fn archived_flag(&self) -> i64 {
        self.archived.unwrap_or(0)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ConversationListItem {
    #[serde(flatten)]
    pub conversation: Conversation,
    pub member_count: i64,
    pub last_body: Option<String>,
    pub last_at: Option<String>,
    pub last_channel: Option<String>,
    pub last_direction: Option<String>,
    pub unread: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    /// email | sms | matrix | agent
    pub channel: String,
    pub direction: String,
    pub body: String,
    pub subject: String,
    pub external_id: String,
    /// Original email Message-ID (for In-Reply-To threading); "" when none.
    pub message_id: String,
    /// JSON array of contact ids involved in the message; "" when unknown.
    pub participants: String,
    pub status: String,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Attachment {
    pub id: String,
    pub message_id: String,
    pub filename: String,
    pub mime: String,
    pub size: i64,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConversationAttachment {
    #[serde(flatten)]
    pub attachment: Attachment,
    pub direction: String,
    pub sent_at: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Appointment {
    pub id: String,
    pub conversation_id: String,
    pub message_id: String,
    pub uid: String,
    pub title: String,
    pub starts_at: String,
    pub ends_at: String,
    pub location: String,
    pub description: String,
    pub organizer: String,
    /// sent | received | accepted | declined | cancelled | planned | removed
    pub status: String,
    pub created_at: String,
}

/// Row shape for the Switchboard email feed.
#[derive(Clone, Debug, Serialize)]
pub struct EmailFeedRow {
    pub id: String,
    pub direction: String,
    pub subject: String,
    pub body: String,
    pub participants: String,
    pub created_at: String,
    pub has_attachments: i64,
}

/// A note-style email harvested from the IMAP notes folder.
#[derive(Clone, Debug, Serialize)]
pub struct NotesMailRow {
    pub id: String,
    pub uid: String,
    pub message_id: String,
    pub subject: String,
    pub body: String,
    pub from_addr: String,
    pub date_iso: String,
    pub created_at: String,
}

// ---------- open / schema / migrations ----------

const CONTACT_COLS: &str = "id, name, email, gv_number, matrix_id, matrix_room_id, \
    color, notes, photo, kind, agent_url, agent_secret, archived, cadence_days, created_at";
const STAGED_COLS: &str = "id, name, channel, handle, met_at, met_where, met_about, \
    notes, expires_at, extended, status, replied, created_at";
const CONV_COLS: &str = "id, name, is_group, matrix_room_id, last_read_at, archived, created_at";
const MESSAGE_COLS: &str = "id, conversation_id, channel, direction, body, subject, \
    external_id, message_id, participants, status, created_at";
const ATTACHMENT_COLS: &str = "id, message_id, filename, mime, size, created_at";
const APPOINTMENT_COLS: &str = "id, conversation_id, message_id, uid, title, starts_at, \
    ends_at, location, description, organizer, status, created_at";

fn contact_from_row(row: &Row) -> rusqlite::Result<Contact> {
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
}

fn staged_from_row(row: &Row) -> rusqlite::Result<StagedContact> {
    Ok(StagedContact {
        id: row.get(0)?,
        name: row.get(1)?,
        channel: row.get(2)?,
        handle: row.get(3)?,
        met_at: row.get(4)?,
        met_where: row.get(5)?,
        met_about: row.get(6)?,
        notes: row.get(7)?,
        expires_at: row.get(8)?,
        extended: row.get(9)?,
        status: row.get(10)?,
        replied: row.get(11)?,
        created_at: row.get(12)?,
    })
}

fn conversation_from_row(row: &Row) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: row.get(0)?,
        name: row.get(1)?,
        is_group: row.get(2)?,
        matrix_room_id: row.get(3)?,
        last_read_at: row.get(4)?,
        archived: Some(row.get(5)?),
        created_at: row.get(6)?,
    })
}

fn message_from_row(row: &Row) -> rusqlite::Result<Message> {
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
}

fn attachment_from_row(row: &Row) -> rusqlite::Result<Attachment> {
    Ok(Attachment {
        id: row.get(0)?,
        message_id: row.get(1)?,
        filename: row.get(2)?,
        mime: row.get(3)?,
        size: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn appointment_from_row(row: &Row) -> rusqlite::Result<Appointment> {
    Ok(Appointment {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        message_id: row.get(2)?,
        uid: row.get(3)?,
        title: row.get(4)?,
        starts_at: row.get(5)?,
        ends_at: row.get(6)?,
        location: row.get(7)?,
        description: row.get(8)?,
        organizer: row.get(9)?,
        status: row.get(10)?,
        created_at: row.get(11)?,
    })
}

pub struct Db {
    conn: Mutex<Connection>,
}

impl Db {
    /// `openDb(path)`: mkdir parent, open/create, WAL, schema, migrations.
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    pub fn open_in_memory() -> Result<Db> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Db> {
        conn.execute_batch("PRAGMA journal_mode = WAL;")?;
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS contacts (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              email TEXT NOT NULL DEFAULT '',
              gv_number TEXT NOT NULL DEFAULT '',
              matrix_id TEXT NOT NULL DEFAULT '',
              matrix_room_id TEXT NOT NULL DEFAULT '',
              color TEXT NOT NULL DEFAULT '',
              notes TEXT NOT NULL DEFAULT '',
              archived INTEGER NOT NULL DEFAULT 0,
              kind TEXT NOT NULL DEFAULT 'person',
              agent_url TEXT NOT NULL DEFAULT '',
              agent_secret TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS conversations (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL DEFAULT '',
              is_group INTEGER NOT NULL DEFAULT 0,
              matrix_room_id TEXT NOT NULL DEFAULT '',
              last_read_at TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS members (
              conversation_id TEXT NOT NULL,
              contact_id TEXT NOT NULL,
              PRIMARY KEY (conversation_id, contact_id)
            );
            CREATE TABLE IF NOT EXISTS messages (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              channel TEXT NOT NULL,
              direction TEXT NOT NULL,
              body TEXT NOT NULL DEFAULT '',
              subject TEXT NOT NULL DEFAULT '',
              external_id TEXT NOT NULL DEFAULT '',
              message_id TEXT NOT NULL DEFAULT '',
              participants TEXT NOT NULL DEFAULT '',
              status TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_conv ON messages(conversation_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_messages_ext ON messages(external_id);
            CREATE INDEX IF NOT EXISTS idx_messages_email_created ON messages(channel, created_at);
            CREATE TABLE IF NOT EXISTS attachments (
              id TEXT PRIMARY KEY,
              message_id TEXT NOT NULL,
              filename TEXT NOT NULL DEFAULT '',
              mime TEXT NOT NULL DEFAULT '',
              size INTEGER NOT NULL DEFAULT 0,
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_attachments_msg ON attachments(message_id);
            CREATE TABLE IF NOT EXISTS appointments (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              message_id TEXT NOT NULL DEFAULT '',
              uid TEXT NOT NULL DEFAULT '',
              title TEXT NOT NULL DEFAULT '',
              starts_at TEXT NOT NULL,
              ends_at TEXT NOT NULL,
              location TEXT NOT NULL DEFAULT '',
              description TEXT NOT NULL DEFAULT '',
              organizer TEXT NOT NULL DEFAULT '',
              status TEXT NOT NULL DEFAULT 'sent',
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_appt_conv ON appointments(conversation_id, starts_at);
            CREATE INDEX IF NOT EXISTS idx_appt_msg ON appointments(message_id);
            CREATE INDEX IF NOT EXISTS idx_appt_uid ON appointments(uid);
            CREATE INDEX IF NOT EXISTS idx_appt_sweep ON appointments(status, created_at);
            CREATE TABLE IF NOT EXISTS kv (
              key TEXT PRIMARY KEY,
              value TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS commitments (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              message_id TEXT NOT NULL DEFAULT '',
              text TEXT NOT NULL,
              owner TEXT NOT NULL DEFAULT 'me',
              due_date TEXT NOT NULL DEFAULT '',
              due_time TEXT NOT NULL DEFAULT '',
              status TEXT NOT NULL DEFAULT 'open',
              source TEXT NOT NULL DEFAULT 'manual',
              last_nudged_at TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_commit_conv ON commitments(conversation_id, status, due_date);
            CREATE INDEX IF NOT EXISTS idx_commit_due ON commitments(status, due_date);
            CREATE INDEX IF NOT EXISTS idx_commit_msg ON commitments(message_id);
            CREATE TABLE IF NOT EXISTS decisions (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              message_id TEXT NOT NULL DEFAULT '',
              text TEXT NOT NULL,
              participants TEXT NOT NULL DEFAULT '[]',
              decided_at TEXT NOT NULL,
              source TEXT NOT NULL DEFAULT 'manual',
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_decision_conv ON decisions(conversation_id, decided_at);
            CREATE TABLE IF NOT EXISTS suggestions (
              id TEXT PRIMARY KEY,
              conversation_id TEXT NOT NULL,
              message_id TEXT NOT NULL,
              class TEXT NOT NULL,
              reason TEXT NOT NULL DEFAULT '',
              due_date TEXT NOT NULL DEFAULT '',
              due_time TEXT NOT NULL DEFAULT '',
              created_at TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_sugg_conv ON suggestions(conversation_id, created_at);
            CREATE INDEX IF NOT EXISTS idx_sugg_msg ON suggestions(message_id);
            CREATE TABLE IF NOT EXISTS language_patterns (
              pattern TEXT NOT NULL,
              class TEXT NOT NULL,
              scope TEXT NOT NULL DEFAULT '',
              confirms INTEGER NOT NULL DEFAULT 0,
              dismissals INTEGER NOT NULL DEFAULT 0,
              retired TEXT NOT NULL DEFAULT '',
              first_seen TEXT NOT NULL,
              last_seen TEXT NOT NULL,
              PRIMARY KEY (pattern, class, scope)
            );
            CREATE TABLE IF NOT EXISTS nudge_state (
              key TEXT PRIMARY KEY,
              snoozed_until INTEGER NOT NULL DEFAULT 0,
              dismissed_until INTEGER NOT NULL DEFAULT 0,
              last_fired_at INTEGER NOT NULL DEFAULT 0
            );
            ",
        )?;
        // Migrations, in TS order. `cols` is the pre-migration snapshot,
        // exactly as in db.ts.
        let cols = table_columns(&conn, "contacts")?;
        let has = |name: &str| cols.iter().any(|c| c == name);
        if !has("archived") {
            conn.execute_batch(
                "ALTER TABLE contacts ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        let conv_cols = table_columns(&conn, "conversations")?;
        if !conv_cols.iter().any(|c| c == "archived") {
            conn.execute_batch(
                "ALTER TABLE conversations ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
            )?;
        }
        if !has("photo") {
            conn.execute_batch("ALTER TABLE contacts ADD COLUMN photo TEXT NOT NULL DEFAULT ''")?;
        }
        if !has("kind") {
            conn.execute_batch(
                "ALTER TABLE contacts ADD COLUMN kind TEXT NOT NULL DEFAULT 'person'",
            )?;
            conn.execute_batch(
                "UPDATE contacts SET kind = 'person' WHERE kind IS NULL OR kind = ''",
            )?;
        }
        if !has("agent_url") {
            conn.execute_batch(
                "ALTER TABLE contacts ADD COLUMN agent_url TEXT NOT NULL DEFAULT ''",
            )?;
        }
        if !has("agent_secret") {
            conn.execute_batch(
                "ALTER TABLE contacts ADD COLUMN agent_secret TEXT NOT NULL DEFAULT ''",
            )?;
        }
        if !has("cadence_days") {
            conn.execute_batch("ALTER TABLE contacts ADD COLUMN cadence_days INTEGER DEFAULT 7")?;
        }
        let msg_cols = table_columns(&conn, "messages")?;
        if !msg_cols.iter().any(|c| c == "message_id") {
            conn.execute_batch(
                "ALTER TABLE messages ADD COLUMN message_id TEXT NOT NULL DEFAULT ''",
            )?;
        }
        if !msg_cols.iter().any(|c| c == "participants") {
            conn.execute_batch(
                "ALTER TABLE messages ADD COLUMN participants TEXT NOT NULL DEFAULT ''",
            )?;
        }
        // Notes-folder mail store (for Abba ingest).
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS notes_mail (
              id TEXT PRIMARY KEY,
              uid TEXT NOT NULL,
              message_id TEXT NOT NULL DEFAULT '',
              subject TEXT NOT NULL DEFAULT '',
              body TEXT NOT NULL DEFAULT '',
              from_addr TEXT NOT NULL DEFAULT '',
              date_iso TEXT NOT NULL,
              created_at TEXT NOT NULL
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_notes_mail_uid ON notes_mail(uid);
            ",
        )?;
        // Greenroom staging shelf.
        conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS staged_contacts (
              id TEXT PRIMARY KEY,
              name TEXT NOT NULL,
              channel TEXT NOT NULL DEFAULT 'email',
              handle TEXT NOT NULL DEFAULT '',
              met_at INTEGER NOT NULL,
              met_where TEXT NOT NULL DEFAULT '',
              met_about TEXT NOT NULL DEFAULT '',
              notes TEXT NOT NULL DEFAULT '',
              expires_at INTEGER NOT NULL,
              extended INTEGER NOT NULL DEFAULT 0,
              status TEXT NOT NULL DEFAULT 'staged',
              replied INTEGER NOT NULL DEFAULT 0,
              created_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_staged_status ON staged_contacts(status, expires_at);
            ",
        )?;
        Ok(Db {
            conn: Mutex::new(conn),
        })
    }

    /// Raw connection access for later units (commitments/nudges/ninep run
    /// their own queries against the same tables, as in TS via getDb()).
    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self.lock();
        f(&conn)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        match self.conn.lock() {
            Ok(conn) => conn,
            Err(poisoned) => {
                // A panic while holding the connection (e.g. inside the
                // staged-promote transaction) must not wedge the DB:
                // recover the guard and roll back any transaction the
                // panicking code left open, so the next caller starts
                // clean instead of silently joining it.
                let conn = poisoned.into_inner();
                let _ = conn.execute_batch("ROLLBACK");
                conn
            }
        }
    }
}

fn table_columns(conn: &Connection, table: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

// ---------- contacts ----------

#[derive(Clone, Debug, Default)]
pub struct NewContact {
    pub name: String,
    pub email: String,
    pub gv_number: String,
    pub matrix_id: String,
    pub matrix_room_id: String,
    pub color: String,
    pub notes: String,
    /// None = absent (defaults ""); the TS row starts photo:"" then spreads.
    pub photo: Option<String>,
    /// None = absent (defaults 7); Some(None) = null (never nudge).
    pub cadence_days: Option<Option<i64>>,
    pub archived: bool,
    pub kind: Option<String>,
    pub agent_url: Option<String>,
    pub agent_secret: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ContactPatch {
    pub name: Option<String>,
    pub email: Option<String>,
    pub gv_number: Option<String>,
    pub matrix_id: Option<String>,
    pub matrix_room_id: Option<String>,
    pub color: Option<String>,
    pub notes: Option<String>,
    pub photo: Option<String>,
    pub kind: Option<String>,
    pub agent_url: Option<String>,
    pub agent_secret: Option<String>,
    pub archived: Option<bool>,
    /// None = absent; Some(None) = set null.
    pub cadence_days: Option<Option<i64>>,
}

fn get_contact(conn: &Connection, id: &str) -> Result<Option<Contact>> {
    let c = conn
        .query_row(
            &format!("SELECT {CONTACT_COLS} FROM contacts WHERE id = ?"),
            params![id],
            contact_from_row,
        )
        .optional()?;
    Ok(c)
}

fn count_active_contacts(conn: &Connection) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM contacts WHERE archived = 0",
        [],
        |r| r.get(0),
    )?)
}

fn valid_cadence(v: Option<i64>) -> Option<i64> {
    match v {
        None => None,
        Some(n) if [3, 7, 14, 30].contains(&n) => Some(n),
        Some(_) => Some(7),
    }
}

impl Db {
    pub fn list_contacts(&self) -> Result<Vec<Contact>> {
        let conn = self.lock();
        query_contacts(
            &conn,
            "SELECT {cols} FROM contacts ORDER BY name COLLATE NOCASE",
        )
    }

    /// Active (non-archived) contacts — the ones that count against MAX_PEOPLE.
    pub fn list_active_contacts(&self) -> Result<Vec<Contact>> {
        let conn = self.lock();
        query_contacts(
            &conn,
            "SELECT {cols} FROM contacts WHERE archived = 0 ORDER BY name COLLATE NOCASE",
        )
    }

    pub fn list_archived_contacts(&self) -> Result<Vec<Contact>> {
        let conn = self.lock();
        query_contacts(
            &conn,
            "SELECT {cols} FROM contacts WHERE archived = 1 ORDER BY name COLLATE NOCASE",
        )
    }

    pub fn get_contact(&self, id: &str) -> Result<Option<Contact>> {
        get_contact(&self.lock(), id)
    }

    pub fn count_contacts(&self) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row("SELECT COUNT(*) FROM contacts", [], |r| r.get(0))?)
    }

    pub fn count_active_contacts(&self) -> Result<i64> {
        count_active_contacts(&self.lock())
    }

    pub fn create_contact(&self, c: NewContact) -> Result<Contact> {
        create_contact_conn(&self.lock(), c)
    }
}

pub(crate) fn create_contact_conn(conn: &Connection, c: NewContact) -> Result<Contact> {
    if count_active_contacts(conn)? >= MAX_PEOPLE {
        return err(format!(
            "Relay keeps things small — {MAX_PEOPLE} contacts maximum."
        ));
    }
    let kind = if c.kind.as_deref() == Some("agent") {
        "agent"
    } else {
        "person"
    };
    let mut agent_url = c.agent_url.clone().unwrap_or_default().trim().to_string();
    let mut agent_secret = c.agent_secret.clone().unwrap_or_default();
    if kind == "agent" {
        if !(agent_url.starts_with("http://") || agent_url.starts_with("https://")) {
            return err("Give the agent an endpoint URL (http:// or https://).");
        }
    } else {
        // People never carry agent credentials.
        agent_url = String::new();
        agent_secret = String::new();
    }
    let row = Contact {
        id: uid(),
        name: c.name,
        email: c.email,
        gv_number: c.gv_number,
        matrix_id: c.matrix_id,
        matrix_room_id: c.matrix_room_id,
        color: c.color,
        notes: c.notes,
        photo: c.photo.unwrap_or_default(),
        kind: kind.to_string(),
        agent_url,
        agent_secret,
        archived: if c.archived { 1 } else { 0 },
        cadence_days: Some(valid_cadence(c.cadence_days.unwrap_or(Some(7)))),
        created_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO contacts (id, name, email, gv_number, matrix_id, matrix_room_id, \
             color, notes, photo, kind, agent_url, agent_secret, archived, cadence_days, \
             created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        params![
            row.id,
            row.name,
            row.email,
            row.gv_number,
            row.matrix_id,
            row.matrix_room_id,
            row.color,
            row.notes,
            row.photo,
            row.kind,
            row.agent_url,
            row.agent_secret,
            row.archived,
            row.cadence(),
            row.created_at
        ],
    )?;
    Ok(row)
}

impl Db {
    pub fn update_contact(&self, id: &str, patch: ContactPatch) -> Result<Option<Contact>> {
        update_contact_conn(&self.lock(), id, patch)
    }
}

pub(crate) fn update_contact_conn(
    conn: &Connection,
    id: &str,
    patch: ContactPatch,
) -> Result<Option<Contact>> {
    let Some(cur) = get_contact(conn, id)? else {
        return Ok(None);
    };
    let mut next = cur;
    if let Some(v) = patch.name {
        next.name = v;
    }
    if let Some(v) = patch.email {
        next.email = v;
    }
    if let Some(v) = patch.gv_number {
        next.gv_number = v;
    }
    if let Some(v) = patch.matrix_id {
        next.matrix_id = v;
    }
    if let Some(v) = patch.matrix_room_id {
        next.matrix_room_id = v;
    }
    if let Some(v) = patch.color {
        next.color = v;
    }
    if let Some(v) = patch.notes {
        next.notes = v;
    }
    if let Some(v) = patch.photo {
        next.photo = v;
    }
    if let Some(v) = patch.kind {
        next.kind = v;
    }
    if let Some(v) = patch.agent_url {
        next.agent_url = v;
    }
    if let Some(v) = patch.agent_secret {
        next.agent_secret = v;
    }
    if let Some(v) = patch.archived {
        next.archived = if v { 1 } else { 0 };
    }
    if let Some(v) = patch.cadence_days {
        next.cadence_days = Some(v);
    }
    next.cadence_days = Some(valid_cadence(next.cadence()));
    next.kind = if next.kind == "agent" {
        "agent"
    } else {
        "person"
    }
    .to_string();
    if next.kind == "person" {
        next.agent_url = String::new();
        next.agent_secret = String::new();
    }
    conn.execute(
        "UPDATE contacts SET name = ?, email = ?, gv_number = ?, matrix_id = ?, \
             matrix_room_id = ?, color = ?, notes = ?, photo = ?, kind = ?, agent_url = ?, \
             agent_secret = ?, archived = ?, cadence_days = ? WHERE id = ?",
        params![
            next.name,
            next.email,
            next.gv_number,
            next.matrix_id,
            next.matrix_room_id,
            next.color,
            next.notes,
            next.photo,
            next.kind,
            next.agent_url,
            next.agent_secret,
            next.archived,
            next.cadence(),
            id
        ],
    )?;
    Ok(Some(next))
}

impl Db {
    /// Delete 1:1 conversations with this contact; remove them from groups.
    /// Returns attachment ids removed, so the caller can delete their files.
    pub fn delete_contact(&self, id: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let mut removed = Vec::new();
        let convs: Vec<(String, i64)> = {
            let mut stmt = conn.prepare(
                "SELECT c.id, c.is_group FROM conversations c \
                 JOIN members m ON m.conversation_id = c.id WHERE m.contact_id = ?",
            )?;
            let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            out
        };
        for (conv_id, is_group) in convs {
            if is_group != 0 {
                conn.execute(
                    "DELETE FROM members WHERE conversation_id = ? AND contact_id = ?",
                    params![conv_id, id],
                )?;
            } else {
                removed.extend(delete_conversation_data(&conn, &conv_id)?);
            }
        }
        conn.execute("DELETE FROM contacts WHERE id = ?", params![id])?;
        Ok(removed)
    }
}

fn query_contacts(conn: &Connection, template: &str) -> Result<Vec<Contact>> {
    let sql = template.replace("{cols}", CONTACT_COLS);
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map([], contact_from_row)?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

// ---------- greenroom (staged contacts) ----------

const STAGED_COLORS: [&str; 8] = [
    "#0a84ff", "#30d158", "#ff9f0a", "#ff453a", "#bf5af2", "#64d2ff", "#ffd60a", "#ff6482",
];

fn staged_color(name: &str) -> &'static str {
    let mut h: u32 = 0;
    for ch in name.chars() {
        // JS: for (const ch of name) h = (h * 31 + ch.charCodeAt(0)) >>> 0
        let code = ch.encode_utf16(&mut [0u16; 2])[0] as u32;
        h = h.wrapping_mul(31).wrapping_add(code);
    }
    STAGED_COLORS[(h % STAGED_COLORS.len() as u32) as usize]
}

/// 10-digit NANP digits, tolerating a leading US country code:
/// `s.replace(/\D/g, "").replace(/^1(\d{10})$/, "$1")`.
pub fn norm_gv_digits(s: &str) -> String {
    let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
    if digits.len() == 11 && digits.starts_with('1') {
        digits[1..].to_string()
    } else {
        digits
    }
}

/// `/^[^@\s]+@[^@\s]+\.[^@\s]+$/`
fn looks_like_email(s: &str) -> bool {
    let Some((local, domain)) = s.split_once('@') else {
        return false;
    };
    if local.is_empty()
        || domain.is_empty()
        || s.chars().any(|c| c.is_whitespace())
        || domain.contains('@')
    {
        return false;
    }
    match domain.rsplit_once('.') {
        Some((before, after)) => !before.is_empty() && !after.is_empty(),
        None => false,
    }
}

#[derive(Clone, Debug, Default)]
pub struct NewStagedContact {
    pub name: String,
    pub channel: String,
    pub handle: String,
    pub met_where: Option<String>,
    pub met_about: Option<String>,
    pub notes: Option<String>,
}

pub(crate) fn set_staged_status_conn(conn: &Connection, id: &str, status: &str) -> Result<()> {
    conn.execute(
        "UPDATE staged_contacts SET status = ? WHERE id = ?",
        params![status, id],
    )?;
    Ok(())
}

fn get_staged_contact(conn: &Connection, id: &str) -> Result<Option<StagedContact>> {
    let s = conn
        .query_row(
            &format!("SELECT {STAGED_COLS} FROM staged_contacts WHERE id = ?"),
            params![id],
            staged_from_row,
        )
        .optional()?;
    Ok(s)
}

impl Db {
    /// Staged + expired rows, soonest-expiring first — the Greenroom shelf.
    pub fn list_staged_contacts(&self) -> Result<Vec<StagedContact>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {STAGED_COLS} FROM staged_contacts \
             WHERE status IN ('staged','expired') ORDER BY expires_at ASC"
        ))?;
        let rows = stmt.query_map([], staged_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_staged_contact(&self, id: &str) -> Result<Option<StagedContact>> {
        get_staged_contact(&self.lock(), id)
    }

    /// Live staged rows only — the ones against the MAX_STAGED cap.
    pub fn count_staged_contacts(&self) -> Result<i64> {
        let conn = self.lock();
        Ok(conn.query_row(
            "SELECT COUNT(*) FROM staged_contacts WHERE status = 'staged'",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn create_staged_contact(&self, s: NewStagedContact) -> Result<StagedContact> {
        let conn = self.lock();
        let name = s.name.trim().to_string();
        if name.is_empty() {
            return err("Give them a name.");
        }
        let channel = s.channel.trim().to_string();
        if !["email", "sms", "matrix"].contains(&channel.as_str()) {
            return err("Pick email, SMS, or Matrix.");
        }
        let mut handle = s.handle.trim().to_string();
        if channel == "email" {
            handle = handle.to_lowercase();
            if !looks_like_email(&handle) {
                return err("That email address doesn't look right.");
            }
        } else if channel == "sms" {
            let d = norm_gv_digits(&handle);
            if d.len() != 10 {
                return err("Give a 10-digit phone number.");
            }
            handle = d;
        } else if handle.is_empty() {
            return err("Give their Matrix user ID.");
        }
        let live: i64 = conn.query_row(
            "SELECT COUNT(*) FROM staged_contacts WHERE status = 'staged'",
            [],
            |r| r.get(0),
        )?;
        if live >= MAX_STAGED {
            return err(format!(
                "The Greenroom holds {MAX_STAGED} people max — promote or release someone first."
            ));
        }
        let t = now_millis();
        let row = StagedContact {
            id: uid(),
            name: js_slice(&name, 60),
            channel,
            handle: js_slice(&handle, 120),
            met_at: t,
            met_where: js_slice(s.met_where.as_deref().unwrap_or("").trim(), 120),
            met_about: js_slice(s.met_about.as_deref().unwrap_or("").trim(), 200),
            notes: js_slice(s.notes.as_deref().unwrap_or("").trim(), 500),
            expires_at: t + STAGE_DAYS * 86_400_000,
            extended: 0,
            status: "staged".to_string(),
            replied: 0,
            created_at: t,
        };
        conn.execute(
            "INSERT INTO staged_contacts (id, name, channel, handle, met_at, met_where, \
             met_about, notes, expires_at, extended, status, replied, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                row.id,
                row.name,
                row.channel,
                row.handle,
                row.met_at,
                row.met_where,
                row.met_about,
                row.notes,
                row.expires_at,
                row.extended,
                row.status,
                row.replied,
                row.created_at
            ],
        )?;
        Ok(row)
    }

    pub fn set_staged_status(&self, id: &str, status: &str) -> Result<()> {
        set_staged_status_conn(&self.lock(), id, status)
    }

    /// One 14-day extension, once ever. Throws otherwise.
    pub fn extend_staged_contact(&self, id: &str) -> Result<StagedContact> {
        let conn = self.lock();
        let s = get_staged_contact(&conn, id)?;
        let Some(mut s) = s.filter(|s| s.status == "staged") else {
            return err("Only staged contacts can be extended.");
        };
        if s.extended != 0 {
            return err("Already extended once — promote them or let them go.");
        }
        s.expires_at += STAGE_DAYS * 86_400_000;
        s.extended = 1;
        conn.execute(
            "UPDATE staged_contacts SET expires_at = ?, extended = 1 WHERE id = ?",
            params![s.expires_at, id],
        )?;
        Ok(s)
    }

    /// Bring an expired entry back for another 14 days.
    pub fn restage_staged_contact(&self, id: &str) -> Result<StagedContact> {
        let conn = self.lock();
        let s = get_staged_contact(&conn, id)?;
        let Some(mut s) = s.filter(|s| s.status == "expired") else {
            return err("Only expired entries can be re-staged.");
        };
        s.status = "staged".to_string();
        s.expires_at = now_millis() + STAGE_DAYS * 86_400_000;
        conn.execute(
            "UPDATE staged_contacts SET status = 'staged', expires_at = ? WHERE id = ?",
            params![s.expires_at, id],
        )?;
        Ok(s)
    }

    pub fn mark_staged_replied(&self, id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE staged_contacts SET replied = 1 WHERE id = ?",
            params![id],
        )?;
        Ok(())
    }

    /// Flip staged rows past their expiry. Returns the number flipped.
    pub fn sweep_staged_contacts(&self, now_ms: i64) -> Result<i64> {
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE staged_contacts SET status = 'expired' \
             WHERE status = 'staged' AND expires_at < ?",
            params![now_ms],
        )?;
        Ok(n as i64)
    }

    /// Staged contact whose email handle matches (case-insensitive). Live only.
    pub fn find_staged_by_email(&self, email: &str) -> Result<Option<StagedContact>> {
        let e = email.trim().to_lowercase();
        if e.is_empty() {
            return Ok(None);
        }
        let conn = self.lock();
        let s = conn
            .query_row(
                &format!(
                    "SELECT {STAGED_COLS} FROM staged_contacts WHERE status = 'staged' \
                     AND channel = 'email' AND lower(handle) = ? LIMIT 1"
                ),
                params![e],
                staged_from_row,
            )
            .optional()?;
        Ok(s)
    }

    /// Staged contact whose phone matches (10 digits, tolerating a leading 1).
    pub fn find_staged_by_gv(&self, digits: &str) -> Result<Option<StagedContact>> {
        let d = norm_gv_digits(digits);
        if d.len() != 10 {
            return Ok(None);
        }
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {STAGED_COLS} FROM staged_contacts \
             WHERE status = 'staged' AND channel = 'sms'"
        ))?;
        let rows = stmt.query_map([], staged_from_row)?;
        for r in rows {
            let r = r?;
            if r.handle == d {
                return Ok(Some(r));
            }
        }
        Ok(None)
    }

    /// Find (or create) the 1:1 conversation for a staged contact.
    pub fn staged_dm_for(&self, staged_id: &str) -> Result<Conversation> {
        let conn = self.lock();
        dm_for_member(&conn, &staged_member_id(staged_id))
    }
}

/// A staged contact shaped like a Contact so the existing conversation/send
/// flow works unchanged: only their one channel's address field is filled.
pub fn staged_pseudo_contact(s: &StagedContact) -> Contact {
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
    Contact {
        id: staged_member_id(&s.id),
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
        matrix_room_id: String::new(),
        color: staged_color(&s.name).to_string(),
        notes,
        photo: String::new(),
        kind: "person".to_string(),
        agent_url: String::new(),
        agent_secret: String::new(),
        archived: 0,
        cadence_days: None,
        created_at: iso_from_millis(s.created_at),
    }
}

// ---------- conversations ----------

fn get_conversation(conn: &Connection, id: &str) -> Result<Option<Conversation>> {
    let c = conn
        .query_row(
            &format!("SELECT {CONV_COLS} FROM conversations WHERE id = ?"),
            params![id],
            conversation_from_row,
        )
        .optional()?;
    Ok(c)
}

fn conversation_members(conn: &Connection, conv_id: &str) -> Result<Vec<Contact>> {
    // Members are contacts, except "staged:<id>" rows which resolve to the
    // staged contact shaped like a Contact.
    let ids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT contact_id FROM members WHERE conversation_id = ?")?;
        let rows = stmt.query_map(params![conv_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };
    let mut out = Vec::new();
    for id in ids {
        if is_staged_member_id(&id) {
            if let Some(s) = get_staged_contact(conn, &id["staged:".len()..])? {
                out.push(staged_pseudo_contact(&s));
            }
        } else if let Some(c) = get_contact(conn, &id)? {
            out.push(c);
        }
    }
    // localeCompare(name, undefined, {sensitivity: "base"}) — case-insensitive.
    out.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

fn find_dm(conn: &Connection, member_id: &str) -> Result<Option<Conversation>> {
    let cols = CONV_COLS
        .split(", ")
        .map(|c| format!("c.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let c = conn
        .query_row(
            &format!(
                "SELECT {cols} FROM conversations c JOIN members m \
                 ON m.conversation_id = c.id WHERE c.is_group = 0 AND m.contact_id = ? LIMIT 1"
            ),
            params![member_id],
            conversation_from_row,
        )
        .optional()?;
    Ok(c)
}

fn dm_for_member(conn: &Connection, member_id: &str) -> Result<Conversation> {
    if let Some(existing) = find_dm(conn, member_id)? {
        return Ok(existing);
    }
    let conv = Conversation {
        id: uid(),
        name: String::new(),
        is_group: 0,
        matrix_room_id: String::new(),
        last_read_at: now_iso(),
        archived: None,
        created_at: now_iso(),
    };
    conn.execute(
        "INSERT INTO conversations (id, name, is_group, matrix_room_id, last_read_at, \
         created_at) VALUES (?, ?, 0, '', ?, ?)",
        params![conv.id, conv.name, conv.last_read_at, conv.created_at],
    )?;
    conn.execute(
        "INSERT INTO members (conversation_id, contact_id) VALUES (?, ?)",
        params![conv.id, member_id],
    )?;
    Ok(conv)
}

impl Db {
    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>> {
        get_conversation(&self.lock(), id)
    }

    pub fn conversation_members(&self, conv_id: &str) -> Result<Vec<Contact>> {
        conversation_members(&self.lock(), conv_id)
    }

    /// Find the 1:1 conversation for a contact, without creating one.
    pub fn find_dm_conversation(&self, contact_id: &str) -> Result<Option<Conversation>> {
        find_dm(&self.lock(), contact_id)
    }

    /// Find (or create) the 1:1 conversation for a contact.
    pub fn dm_for(&self, contact_id: &str) -> Result<Conversation> {
        dm_for_member(&self.lock(), contact_id)
    }

    pub fn create_group(
        &self,
        name: &str,
        member_ids: &[String],
        matrix_room_id: &str,
    ) -> Result<Conversation> {
        let conn = self.lock();
        let mut unique: Vec<&String> = Vec::new();
        for id in member_ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        if unique.is_empty() {
            return err("Add at least one person to the group.");
        }
        if unique.len() as i64 + 1 > MAX_PEOPLE {
            return err(format!(
                "Groups are small by design — {MAX_PEOPLE} people maximum, you included."
            ));
        }
        // v1: agents chat 1:1 only.
        for mid in &unique {
            if let Some(m) = get_contact(&conn, mid)? {
                if m.kind == "agent" {
                    return err("AI agents chat 1:1 only — they can't join groups (v1).");
                }
            }
        }
        let trimmed = name.trim();
        let conv = Conversation {
            id: uid(),
            name: if trimmed.is_empty() { "Group" } else { trimmed }.to_string(),
            is_group: 1,
            matrix_room_id: matrix_room_id.to_string(),
            last_read_at: now_iso(),
            archived: None,
            created_at: now_iso(),
        };
        conn.execute(
            "INSERT INTO conversations (id, name, is_group, matrix_room_id, last_read_at, \
             created_at) VALUES (?, ?, 1, ?, ?, ?)",
            params![
                conv.id,
                conv.name,
                conv.matrix_room_id,
                conv.last_read_at,
                conv.created_at
            ],
        )?;
        for mid in unique {
            conn.execute(
                "INSERT OR IGNORE INTO members (conversation_id, contact_id) VALUES (?, ?)",
                params![conv.id, mid],
            )?;
        }
        Ok(conv)
    }

    pub fn list_conversations(&self, include_archived: bool) -> Result<Vec<ConversationListItem>> {
        let conn = self.lock();
        let cols = CONV_COLS
            .split(", ")
            .map(|c| format!("c.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT {cols},
              (SELECT COUNT(*) FROM members m WHERE m.conversation_id = c.id) AS member_count,
              (SELECT body FROM messages WHERE conversation_id = c.id ORDER BY created_at DESC LIMIT 1) AS last_body,
              (SELECT created_at FROM messages WHERE conversation_id = c.id ORDER BY created_at DESC LIMIT 1) AS last_at,
              (SELECT channel FROM messages WHERE conversation_id = c.id ORDER BY created_at DESC LIMIT 1) AS last_channel,
              (SELECT direction FROM messages WHERE conversation_id = c.id ORDER BY created_at DESC LIMIT 1) AS last_direction,
              (SELECT COUNT(*) FROM messages WHERE conversation_id = c.id AND direction = 'in' AND created_at > c.last_read_at) AS unread
            FROM conversations c
            {}
            ORDER BY COALESCE(last_at, c.created_at) DESC",
            if include_archived { "" } else { "WHERE c.archived = 0" }
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map([], |row| {
            Ok(ConversationListItem {
                conversation: conversation_from_row(row)?,
                member_count: row.get(7)?,
                last_body: row.get(8)?,
                last_at: row.get(9)?,
                last_channel: row.get(10)?,
                last_direction: row.get(11)?,
                unread: row.get(12)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Archive (or unarchive) a conversation. Archived threads stay routable
    /// but hide from the list.
    pub fn set_conversation_archived(&self, id: &str, archived: bool) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE conversations SET archived = ? WHERE id = ?",
            params![if archived { 1 } else { 0 }, id],
        )?;
        Ok(())
    }

    /// `UPDATE conversations SET name = ?, matrix_room_id = ? WHERE id = ?`
    /// (the conversation PATCH route).
    pub fn update_conversation_fields(
        &self,
        id: &str,
        name: &str,
        matrix_room_id: &str,
    ) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE conversations SET name = ?, matrix_room_id = ? WHERE id = ?",
            params![name, matrix_room_id, id],
        )?;
        Ok(())
    }

    pub fn mark_read(&self, conv_id: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "UPDATE conversations SET last_read_at = ? WHERE id = ?",
            params![now_iso(), conv_id],
        )?;
        Ok(())
    }
}

// ---------- messages ----------

#[derive(Clone, Debug, Default)]
pub struct NewMessage {
    pub conversation_id: String,
    pub channel: String,
    pub direction: String,
    pub body: String,
    pub subject: String,
    pub external_id: String,
    pub status: String,
    /// None/empty = now.
    pub created_at: Option<String>,
    pub message_id: Option<String>,
    /// None = the conversation's current member ids.
    pub participants: Option<Vec<String>>,
}

impl Db {
    pub fn list_messages(
        &self,
        conv_id: &str,
        limit: i64,
        before: Option<&str>,
    ) -> Result<Vec<Message>> {
        let conn = self.lock();
        let mut out = Vec::new();
        match before.filter(|b| !b.is_empty()) {
            Some(before) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages WHERE conversation_id = ? \
                     AND created_at < ? ORDER BY created_at DESC LIMIT ?"
                ))?;
                let rows = stmt.query_map(params![conv_id, before, limit], message_from_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {MESSAGE_COLS} FROM messages WHERE conversation_id = ? \
                     ORDER BY created_at DESC LIMIT ?"
                ))?;
                let rows = stmt.query_map(params![conv_id, limit], message_from_row)?;
                for r in rows {
                    out.push(r?);
                }
            }
        }
        Ok(out)
    }

    /// Email-channel messages for the Switchboard feed, ascending by time.
    pub fn list_email_messages(&self, since_iso: &str, limit: i64) -> Result<Vec<EmailFeedRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT m.id, m.direction, m.subject, m.body, m.participants, m.created_at, \
                    (SELECT COUNT(*) FROM attachments a WHERE a.message_id = m.id) \
                        AS has_attachments \
             FROM messages m \
             WHERE m.channel = 'email' AND m.created_at > ? \
             ORDER BY m.created_at ASC, m.id ASC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![since_iso, limit], |row| {
            Ok(EmailFeedRow {
                id: row.get(0)?,
                direction: row.get(1)?,
                subject: row.get(2)?,
                body: row.get(3)?,
                participants: row.get(4)?,
                created_at: row.get(5)?,
                has_attachments: row.get(6)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Insert a harvested note email; dedupes on IMAP uid (INSERT OR IGNORE).
    pub fn insert_notes_mail(
        &self,
        uid_: &str,
        message_id: Option<&str>,
        subject: Option<&str>,
        body: Option<&str>,
        from_addr: Option<&str>,
        date_iso: &str,
    ) -> Result<NotesMailRow> {
        let conn = self.lock();
        let row = NotesMailRow {
            id: uid(),
            uid: uid_.to_string(),
            message_id: message_id.unwrap_or("").to_string(),
            subject: subject.unwrap_or("").to_string(),
            body: body.unwrap_or("").to_string(),
            from_addr: from_addr.unwrap_or("").to_string(),
            date_iso: date_iso.to_string(),
            created_at: now_iso(),
        };
        conn.execute(
            "INSERT OR IGNORE INTO notes_mail (id, uid, message_id, subject, body, \
             from_addr, date_iso, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                row.id,
                row.uid,
                row.message_id,
                row.subject,
                row.body,
                row.from_addr,
                row.date_iso,
                row.created_at
            ],
        )?;
        Ok(row)
    }

    pub fn has_notes_mail_uid(&self, uid_: &str) -> Result<bool> {
        let conn = self.lock();
        let r: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM notes_mail WHERE uid = ? LIMIT 1",
                params![uid_],
                |r| r.get(0),
            )
            .optional()?;
        Ok(r.is_some())
    }

    /// Note emails for the Abba ingest feed, ascending by date.
    pub fn list_notes_mail(&self, since_iso: &str, limit: i64) -> Result<Vec<NotesMailRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT id, uid, message_id, subject, body, from_addr, date_iso, created_at \
             FROM notes_mail WHERE date_iso > ? ORDER BY date_iso ASC, id ASC LIMIT ?",
        )?;
        let rows = stmt.query_map(params![since_iso, limit], |row| {
            Ok(NotesMailRow {
                id: row.get(0)?,
                uid: row.get(1)?,
                message_id: row.get(2)?,
                subject: row.get(3)?,
                body: row.get(4)?,
                from_addr: row.get(5)?,
                date_iso: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn insert_message(&self, m: NewMessage) -> Result<Message> {
        let conn = self.lock();
        let parts = match m.participants {
            Some(p) => p,
            None => conversation_members(&conn, &m.conversation_id)?
                .into_iter()
                .map(|c| c.id)
                .collect(),
        };
        let row = Message {
            id: uid(),
            conversation_id: m.conversation_id,
            channel: m.channel,
            direction: m.direction,
            body: m.body,
            subject: m.subject,
            external_id: m.external_id,
            message_id: m.message_id.unwrap_or_default(),
            participants: serde_json::to_string(&parts).unwrap_or_else(|_| "[]".to_string()),
            status: m.status,
            created_at: m
                .created_at
                .filter(|s| !s.is_empty())
                .unwrap_or_else(now_iso),
        };
        conn.execute(
            "INSERT INTO messages (id, conversation_id, channel, direction, body, subject, \
             external_id, message_id, participants, status, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                row.id,
                row.conversation_id,
                row.channel,
                row.direction,
                row.body,
                row.subject,
                row.external_id,
                row.message_id,
                row.participants,
                row.status,
                row.created_at
            ],
        )?;
        Ok(row)
    }

    /// One message by id (the routes' `SELECT * FROM messages WHERE id = ?`).
    pub fn get_message(&self, id: &str) -> Result<Option<Message>> {
        let conn = self.lock();
        let m = conn
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM messages WHERE id = ?"),
                params![id],
                message_from_row,
            )
            .optional()?;
        Ok(m)
    }

    /// One message scoped to its conversation (reply/retry lookups).
    pub fn get_message_in_conversation(&self, id: &str, conv_id: &str) -> Result<Option<Message>> {
        let conn = self.lock();
        let m = conn
            .query_row(
                &format!(
                    "SELECT {MESSAGE_COLS} FROM messages \
                     WHERE id = ? AND conversation_id = ?"
                ),
                params![id, conv_id],
                message_from_row,
            )
            .optional()?;
        Ok(m)
    }

    /// Flip a failed outbound row to sent in place (retry; `recordSent`).
    /// Returns the updated row, or None when the id is gone.
    pub fn mark_message_sent(
        &self,
        id: &str,
        channel: &str,
        body: &str,
        subject: &str,
        external_id: &str,
        message_id: &str,
    ) -> Result<Option<Message>> {
        let conn = self.lock();
        conn.execute(
            "UPDATE messages SET channel = ?, direction = 'out', body = ?, \
             subject = ?, external_id = ?, message_id = ?, status = 'sent' \
             WHERE id = ?",
            params![channel, body, subject, external_id, message_id, id],
        )?;
        let m = conn
            .query_row(
                &format!("SELECT {MESSAGE_COLS} FROM messages WHERE id = ?"),
                params![id],
                message_from_row,
            )
            .optional()?;
        Ok(m)
    }

    pub fn has_external_id(&self, external_id: &str) -> Result<bool> {
        let conn = self.lock();
        let r: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM messages WHERE external_id = ? LIMIT 1",
                params![external_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(r.is_some())
    }
}

// ---------- attachments ----------

impl Db {
    /// File bytes live on disk under <data>/attachments/<id>; this is metadata.
    pub fn insert_attachment(
        &self,
        message_id: &str,
        filename: &str,
        mime: &str,
        size: i64,
    ) -> Result<Attachment> {
        let conn = self.lock();
        let row = Attachment {
            id: uid(),
            message_id: message_id.to_string(),
            filename: filename.to_string(),
            mime: mime.to_string(),
            size,
            created_at: now_iso(),
        };
        conn.execute(
            "INSERT INTO attachments (id, message_id, filename, mime, size, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
            params![
                row.id,
                row.message_id,
                row.filename,
                row.mime,
                row.size,
                row.created_at
            ],
        )?;
        Ok(row)
    }

    pub fn get_attachment(&self, id: &str) -> Result<Option<Attachment>> {
        let conn = self.lock();
        let a = conn
            .query_row(
                &format!("SELECT {ATTACHMENT_COLS} FROM attachments WHERE id = ?"),
                params![id],
                attachment_from_row,
            )
            .optional()?;
        Ok(a)
    }

    /// All attachments for a set of message ids, in one query.
    pub fn list_attachments_for_messages(&self, message_ids: &[String]) -> Result<Vec<Attachment>> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.lock();
        let placeholders = vec!["?"; message_ids.len()].join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT {ATTACHMENT_COLS} FROM attachments \
             WHERE message_id IN ({placeholders}) ORDER BY created_at, rowid"
        ))?;
        let rows = stmt.query_map(params_from_iter(message_ids.iter()), attachment_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Newest files shared in a conversation, for the shared-files widget.
    pub fn list_conversation_attachments(
        &self,
        conv_id: &str,
        limit: i64,
    ) -> Result<Vec<ConversationAttachment>> {
        let conn = self.lock();
        query_conversation_attachments(
            &conn,
            "SELECT a.id, a.message_id, a.filename, a.mime, a.size, a.created_at, \
                    m.direction AS direction, m.created_at AS sent_at \
             FROM attachments a JOIN messages m ON m.id = a.message_id \
             WHERE m.conversation_id = ? \
             ORDER BY m.created_at DESC, a.created_at DESC LIMIT ?",
            params![conv_id, limit],
        )
    }

    /// Search a conversation's attachments by filename, last `days` days.
    /// Case-insensitive substring; LIKE wildcards in the query are escaped.
    pub fn search_conversation_attachments(
        &self,
        conv_id: &str,
        q: &str,
        days: i64,
        limit: i64,
    ) -> Result<Vec<ConversationAttachment>> {
        let conn = self.lock();
        let mut like = String::from("%");
        for c in q.chars() {
            if ['\\', '%', '_'].contains(&c) {
                like.push('\\');
            }
            like.push(c);
        }
        like.push('%');
        let days_int = if days == 0 { 90 } else { days }.clamp(1, 365);
        query_conversation_attachments(
            &conn,
            "SELECT a.id, a.message_id, a.filename, a.mime, a.size, a.created_at, \
                    m.direction AS direction, m.created_at AS sent_at \
             FROM attachments a JOIN messages m ON m.id = a.message_id \
             WHERE m.conversation_id = ? \
               AND a.filename LIKE ? ESCAPE '\\' \
               AND m.created_at >= datetime('now', '-' || ? || ' days') \
             ORDER BY m.created_at DESC, a.created_at DESC LIMIT ?",
            params![conv_id, like, days_int, limit],
        )
    }
}

fn query_conversation_attachments(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<ConversationAttachment>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(params, |row| {
        Ok(ConversationAttachment {
            attachment: attachment_from_row(row)?,
            direction: row.get(6)?,
            sent_at: row.get(7)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

// ---------- appointments ----------

#[derive(Clone, Debug, Default)]
pub struct NewAppointment {
    pub conversation_id: String,
    pub message_id: Option<String>,
    pub uid: Option<String>,
    pub title: String,
    pub starts_at: String,
    pub ends_at: String,
    pub location: Option<String>,
    pub description: Option<String>,
    pub organizer: Option<String>,
    pub status: Option<String>,
}

fn get_appointment(conn: &Connection, id: &str) -> Result<Option<Appointment>> {
    let a = conn
        .query_row(
            &format!("SELECT {APPOINTMENT_COLS} FROM appointments WHERE id = ?"),
            params![id],
            appointment_from_row,
        )
        .optional()?;
    Ok(a)
}

impl Db {
    pub fn insert_appointment(&self, a: NewAppointment) -> Result<Appointment> {
        let conn = self.lock();
        let row = Appointment {
            id: uid(),
            conversation_id: a.conversation_id,
            message_id: a.message_id.unwrap_or_default(),
            uid: a.uid.unwrap_or_default(),
            title: a.title,
            starts_at: a.starts_at,
            ends_at: a.ends_at,
            location: a.location.unwrap_or_default(),
            description: a.description.unwrap_or_default(),
            organizer: a.organizer.unwrap_or_default(),
            status: a
                .status
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "sent".to_string()),
            created_at: now_iso(),
        };
        conn.execute(
            "INSERT INTO appointments (id, conversation_id, message_id, uid, title, \
             starts_at, ends_at, location, description, organizer, status, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                row.id,
                row.conversation_id,
                row.message_id,
                row.uid,
                row.title,
                row.starts_at,
                row.ends_at,
                row.location,
                row.description,
                row.organizer,
                row.status,
                row.created_at
            ],
        )?;
        Ok(row)
    }

    /// Every appointment in a conversation, chronological. Removed invites
    /// are hidden from the diary.
    pub fn list_appointments(&self, conv_id: &str) -> Result<Vec<Appointment>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {APPOINTMENT_COLS} FROM appointments \
             WHERE conversation_id = ? AND status != 'removed' \
             ORDER BY starts_at, created_at"
        ))?;
        let rows = stmt.query_map(params![conv_id], appointment_from_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_appointment(&self, id: &str) -> Result<Option<Appointment>> {
        get_appointment(&self.lock(), id)
    }

    pub fn get_appointment_by_uid(&self, uid_: &str) -> Result<Option<Appointment>> {
        if uid_.is_empty() {
            return Ok(None);
        }
        let conn = self.lock();
        let a = conn
            .query_row(
                &format!("SELECT {APPOINTMENT_COLS} FROM appointments WHERE uid = ? LIMIT 1"),
                params![uid_],
                appointment_from_row,
            )
            .optional()?;
        Ok(a)
    }

    /// First appointment per message, for a batch of message ids.
    pub fn get_appointments_for_messages(
        &self,
        message_ids: &[String],
    ) -> Result<HashMap<String, Appointment>> {
        let mut out = HashMap::new();
        if message_ids.is_empty() {
            return Ok(out);
        }
        let conn = self.lock();
        let placeholders = vec!["?"; message_ids.len()].join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT {APPOINTMENT_COLS} FROM appointments \
             WHERE message_id IN ({placeholders}) ORDER BY created_at"
        ))?;
        let rows = stmt.query_map(params_from_iter(message_ids.iter()), appointment_from_row)?;
        for r in rows {
            let r = r?;
            if !r.message_id.is_empty() {
                out.entry(r.message_id.clone()).or_insert(r);
            }
        }
        Ok(out)
    }

    pub fn set_appointment_status(&self, id: &str, status: &str) -> Result<Option<Appointment>> {
        let conn = self.lock();
        conn.execute(
            "UPDATE appointments SET status = ? WHERE id = ?",
            params![status, id],
        )?;
        get_appointment(&conn, id)
    }

    /// Mark an unresponded invitation as removed. The row stays (UID dedupe
    /// keeps working) but no longer renders. Callers must only pass
    /// appointments whose status is 'sent' or 'received'.
    pub fn remove_appointment(&self, id: &str) -> Result<Option<Appointment>> {
        let conn = self.lock();
        conn.execute(
            "UPDATE appointments SET status = 'removed' WHERE id = ?",
            params![id],
        )?;
        get_appointment(&conn, id)
    }

    /// Silently drop unresponded invites older than 24h (by creation time).
    /// Never touches responded invites or diary entries ('planned').
    /// Returns the number of rows moved (for tests; the server never logs it).
    pub fn sweep_stale_appointments(&self, cutoff_iso: Option<&str>) -> Result<i64> {
        let cutoff = cutoff_iso
            .map(|s| s.to_string())
            .unwrap_or_else(|| iso_from_millis(now_millis() - 24 * 3600 * 1000));
        let conn = self.lock();
        let n = conn.execute(
            "UPDATE appointments SET status = 'removed' \
             WHERE status IN ('sent','received') AND created_at < ?",
            params![cutoff],
        )?;
        Ok(n as i64)
    }
}

// ---------- conversation deletion / kv ----------

fn delete_conversation_data(conn: &Connection, conv_id: &str) -> Result<Vec<String>> {
    let ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT a.id AS id FROM attachments a JOIN messages m ON m.id = a.message_id \
             WHERE m.conversation_id = ?",
        )?;
        let rows = stmt.query_map(params![conv_id], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        out
    };
    conn.execute(
        "DELETE FROM attachments WHERE message_id IN \
         (SELECT id FROM messages WHERE conversation_id = ?)",
        params![conv_id],
    )?;
    conn.execute(
        "DELETE FROM messages WHERE conversation_id = ?",
        params![conv_id],
    )?;
    conn.execute(
        "DELETE FROM members WHERE conversation_id = ?",
        params![conv_id],
    )?;
    // Commitments tracker: drop the conversation's commitments, decisions,
    // suggestions, and learned language patterns (scoped rows only).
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
    conn.execute("DELETE FROM conversations WHERE id = ?", params![conv_id])?;
    Ok(ids)
}

impl Db {
    /// Delete every message in a conversation (plus members + the row).
    /// Returns attachment ids removed, so the caller can delete their files.
    pub fn delete_conversation_data(&self, conv_id: &str) -> Result<Vec<String>> {
        delete_conversation_data(&self.lock(), conv_id)
    }

    pub fn kv_get(&self, key: &str) -> Result<String> {
        let conn = self.lock();
        let v: Option<String> = conn
            .query_row("SELECT value FROM kv WHERE key = ?", params![key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v.unwrap_or_default())
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "INSERT INTO kv (key, value) VALUES (?, ?) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_db_path(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("relay-rs-db-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("data").join("relay.db")
    }

    fn person(db: &Db, name: &str) -> Contact {
        db.create_contact(NewContact {
            name: name.to_string(),
            email: format!("{}@example.com", name.to_lowercase()),
            ..Default::default()
        })
        .unwrap()
    }

    fn msg(db: &Db, conv: &str, body: &str, created_at: &str) -> Message {
        db.insert_message(NewMessage {
            conversation_id: conv.to_string(),
            channel: "email".to_string(),
            direction: "in".to_string(),
            body: body.to_string(),
            created_at: Some(created_at.to_string()),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn iso_and_uid_shapes() {
        assert_eq!(iso_from_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_from_millis(1_700_000_000_123),
            "2023-11-14T22:13:20.123Z"
        );
        let id = uid();
        assert_eq!(id.len(), 36);
        assert_eq!(&id[14..15], "4"); // version
        assert!(["8", "9", "a", "b"].contains(&&id[19..20])); // variant
        assert_ne!(uid(), uid());
    }

    #[test]
    fn fresh_schema_fourteen_tables_wal_and_reopen() {
        let path = temp_db_path("fresh");
        {
            let db = Db::open(&path).unwrap();
            let tables: Vec<String> = db
                .with_conn(|conn| {
                    let mut stmt = conn.prepare(
                        "SELECT name FROM sqlite_master WHERE type='table' \
                         AND name NOT LIKE 'sqlite_%' ORDER BY name",
                    )?;
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(r?);
                    }
                    Ok(out)
                })
                .unwrap();
            assert_eq!(
                tables,
                [
                    "appointments",
                    "attachments",
                    "commitments",
                    "contacts",
                    "conversations",
                    "decisions",
                    "kv",
                    "language_patterns",
                    "members",
                    "messages",
                    "notes_mail",
                    "nudge_state",
                    "staged_contacts",
                    "suggestions",
                ]
            );
            let mode: String = db
                .with_conn(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?))
                .unwrap();
            assert_eq!(mode, "wal");
            person(&db, "Pal");
        }
        // Reopen: migrations idempotent, data survives.
        let db = Db::open(&path).unwrap();
        assert_eq!(db.count_active_contacts().unwrap(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn old_schema_migrates_with_backfill() {
        let path = temp_db_path("old");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        {
            // Pre-migration shape: no archived/photo/kind/agent/cadence on
            // contacts, no archived on conversations, no message_id /
            // participants on messages.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE contacts (id TEXT PRIMARY KEY, name TEXT NOT NULL,
                   email TEXT NOT NULL DEFAULT '', gv_number TEXT NOT NULL DEFAULT '',
                   matrix_id TEXT NOT NULL DEFAULT '', matrix_room_id TEXT NOT NULL DEFAULT '',
                   color TEXT NOT NULL DEFAULT '', notes TEXT NOT NULL DEFAULT '',
                   created_at TEXT NOT NULL);
                 CREATE TABLE conversations (id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
                   is_group INTEGER NOT NULL DEFAULT 0, matrix_room_id TEXT NOT NULL DEFAULT '',
                   last_read_at TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
                 CREATE TABLE messages (id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL,
                   channel TEXT NOT NULL, direction TEXT NOT NULL, body TEXT NOT NULL DEFAULT '',
                   subject TEXT NOT NULL DEFAULT '', external_id TEXT NOT NULL DEFAULT '',
                   status TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
                 INSERT INTO contacts (id, name, email, created_at)
                   VALUES ('c1', 'Old Pal', 'pal@example.com', '2025-01-01T00:00:00.000Z');
                 INSERT INTO conversations (id, created_at)
                   VALUES ('v1', '2025-01-01T00:00:00.000Z');
                 INSERT INTO messages (id, conversation_id, channel, direction, body, created_at)
                   VALUES ('m1', 'v1', 'email', 'in', 'hi', '2025-01-01T00:00:00.000Z');",
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let c = db.get_contact("c1").unwrap().unwrap();
        assert_eq!(c.kind, "person");
        assert_eq!(c.archived, 0);
        assert_eq!(c.photo, "");
        assert_eq!(c.agent_url, "");
        assert_eq!(c.cadence(), Some(7));
        assert_eq!(
            db.get_conversation("v1").unwrap().unwrap().archived,
            Some(0)
        );
        let msgs = db.list_messages("v1", 10, None).unwrap();
        assert_eq!(msgs[0].message_id, "");
        assert_eq!(msgs[0].participants, "");
        let _ = std::fs::remove_dir_all(path.parent().unwrap().parent().unwrap());
    }

    #[test]
    fn contacts_cap_agent_and_cadence_rules() {
        let db = Db::open_in_memory().unwrap();
        // Agent needs a URL; people never carry agent credentials.
        let e = db
            .create_contact(NewContact {
                name: "Bot".into(),
                kind: Some("agent".into()),
                agent_url: Some("ftp://x".into()),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(e.0, "Give the agent an endpoint URL (http:// or https://).");
        let bot = db
            .create_contact(NewContact {
                name: "Bot".into(),
                kind: Some("agent".into()),
                agent_url: Some(" http://127.0.0.1:3009/api/chat ".into()),
                agent_secret: Some("sekrit".into()),
                cadence_days: Some(None),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(bot.agent_url, "http://127.0.0.1:3009/api/chat");
        assert_eq!(bot.cadence(), None);
        let pal = db
            .create_contact(NewContact {
                name: "Pal".into(),
                agent_url: Some("http://x".into()),
                agent_secret: Some("sekrit".into()),
                cadence_days: Some(Some(5)),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(pal.agent_url, "");
        assert_eq!(pal.agent_secret, "");
        assert_eq!(pal.cadence(), Some(7)); // invalid cadence coerces to 7

        // Update: kind flip to person clears agent fields; archived coerces.
        let bot = db
            .update_contact(
                &bot.id,
                ContactPatch {
                    kind: Some("person".into()),
                    archived: Some(true),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert_eq!(bot.agent_url, "");
        assert_eq!(bot.archived, 1);
        assert!(db
            .update_contact("nope", ContactPatch::default())
            .unwrap()
            .is_none());

        // Cap: 8 active max (bot archived, pal + 7 more = 8).
        for i in 0..7 {
            person(&db, &format!("P{i}"));
        }
        assert_eq!(db.count_active_contacts().unwrap(), 8);
        let e = db
            .create_contact(NewContact {
                name: "One Too Many".into(),
                ..Default::default()
            })
            .unwrap_err();
        assert_eq!(e.0, "Relay keeps things small — 8 contacts maximum.");
        assert_eq!(db.list_archived_contacts().unwrap().len(), 1);
    }

    #[test]
    fn staged_validation_lifecycle_and_pseudo() {
        let db = Db::open_in_memory().unwrap();
        let bad = |s: NewStagedContact| db.create_staged_contact(s).unwrap_err().0;
        assert_eq!(bad(NewStagedContact::default()), "Give them a name.");
        assert_eq!(
            bad(NewStagedContact {
                name: "A".into(),
                channel: "pigeon".into(),
                ..Default::default()
            }),
            "Pick email, SMS, or Matrix."
        );
        assert_eq!(
            bad(NewStagedContact {
                name: "A".into(),
                channel: "email".into(),
                handle: "nope".into(),
                ..Default::default()
            }),
            "That email address doesn't look right."
        );
        assert_eq!(
            bad(NewStagedContact {
                name: "A".into(),
                channel: "sms".into(),
                handle: "123".into(),
                ..Default::default()
            }),
            "Give a 10-digit phone number."
        );
        assert_eq!(
            bad(NewStagedContact {
                name: "A".into(),
                channel: "matrix".into(),
                ..Default::default()
            }),
            "Give their Matrix user ID."
        );

        let s = db
            .create_staged_contact(NewStagedContact {
                name: "Pal".into(),
                channel: "sms".into(),
                handle: "+1 (513) 555-0100".into(),
                met_where: Some("the market".into()),
                met_about: Some("juice".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s.handle, "5135550100");
        assert_eq!(s.expires_at - s.created_at, 14 * 86_400_000);
        assert_eq!(
            db.find_staged_by_gv("15135550100").unwrap().unwrap().id,
            s.id
        );
        assert!(db.find_staged_by_email("").unwrap().is_none());

        let pseudo = staged_pseudo_contact(&s);
        assert_eq!(pseudo.id, format!("staged:{}", s.id));
        assert_eq!(pseudo.gv_number, "5135550100");
        assert_eq!(pseudo.email, "");
        assert_eq!(pseudo.notes, "Met at the market — juice");
        assert_eq!(pseudo.color, "#ff453a"); // stagedColor("Pal")
                                             // TS pseudo-contact omits cadence_days from JSON entirely.
        let json = serde_json::to_value(&pseudo).unwrap();
        assert!(json.get("cadence_days").is_none());

        // Extend once, then sweep past expiry, restage, sweep again.
        let s2 = db.extend_staged_contact(&s.id).unwrap();
        assert_eq!(s2.expires_at, s.expires_at + 14 * 86_400_000);
        assert_eq!(
            db.extend_staged_contact(&s.id).unwrap_err().0,
            "Already extended once — promote them or let them go."
        );
        assert_eq!(db.sweep_staged_contacts(s2.expires_at + 1).unwrap(), 1);
        assert_eq!(db.count_staged_contacts().unwrap(), 0);
        let s3 = db.restage_staged_contact(&s.id).unwrap();
        assert_eq!(s3.status, "staged");
        assert_eq!(
            db.restage_staged_contact(&s.id).unwrap_err().0,
            "Only expired entries can be re-staged."
        );

        // Staged DM resolves through conversation_members as a pseudo-contact.
        let conv = db.staged_dm_for(&s.id).unwrap();
        assert_eq!(db.staged_dm_for(&s.id).unwrap().id, conv.id);
        let members = db.conversation_members(&conv.id).unwrap();
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].name, "Pal");
    }

    #[test]
    fn groups_dm_and_conversation_list() {
        let db = Db::open_in_memory().unwrap();
        let pal = person(&db, "Pal");
        let sam = person(&db, "Sam");
        let bot = db
            .create_contact(NewContact {
                name: "Bot".into(),
                kind: Some("agent".into()),
                agent_url: Some("http://x".into()),
                ..Default::default()
            })
            .unwrap();

        assert_eq!(
            db.create_group("G", &[], "").unwrap_err().0,
            "Add at least one person to the group."
        );
        assert_eq!(
            db.create_group("G", &[bot.id.clone()], "").unwrap_err().0,
            "AI agents chat 1:1 only — they can't join groups (v1)."
        );
        let many: Vec<String> = (0..8).map(|i| format!("x{i}")).collect();
        assert_eq!(
            db.create_group("G", &many, "").unwrap_err().0,
            "Groups are small by design — 8 people maximum, you included."
        );

        let group = db
            .create_group(
                "  ",
                &[sam.id.clone(), pal.id.clone(), sam.id.clone()],
                "!room:x",
            )
            .unwrap();
        assert_eq!(group.name, "Group");
        assert_eq!(group.archived, None); // TS constructed object omits it
        let members = db.conversation_members(&group.id).unwrap();
        assert_eq!(
            members.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            ["Pal", "Sam"] // localeCompare base: alphabetical
        );

        let dm = db.dm_for(&pal.id).unwrap();
        assert_eq!(db.dm_for(&pal.id).unwrap().id, dm.id);
        assert!(db.find_dm_conversation(&sam.id).unwrap().is_none());
        msg(&db, &dm.id, "hello", "2999-01-01T00:00:00.000Z");
        let list = db.list_conversations(false).unwrap();
        let dm_item = list.iter().find(|i| i.conversation.id == dm.id).unwrap();
        assert_eq!(dm_item.member_count, 1);
        assert_eq!(dm_item.last_body.as_deref(), Some("hello"));
        assert_eq!(dm_item.unread, 1);
        db.mark_read(&dm.id).unwrap();
        // last_read_at is now, message is year 2999: still unread. Use a
        // past message in the group to check the read path instead.
        msg(&db, &group.id, "old", "2000-01-01T00:00:00.000Z");
        db.mark_read(&group.id).unwrap();
        let list = db.list_conversations(false).unwrap();
        assert_eq!(
            list.iter()
                .find(|i| i.conversation.id == group.id)
                .unwrap()
                .unread,
            0
        );
        db.set_conversation_archived(&group.id, true).unwrap();
        assert_eq!(db.list_conversations(false).unwrap().len(), 1);
        assert_eq!(db.list_conversations(true).unwrap().len(), 2);
    }

    #[test]
    fn messages_feeds_and_notes() {
        let db = Db::open_in_memory().unwrap();
        let pal = person(&db, "Pal");
        let dm = db.dm_for(&pal.id).unwrap();
        let m1 = msg(&db, &dm.id, "first", "2026-01-01T00:00:00.000Z");
        // Participants default to current members.
        assert_eq!(m1.participants, format!("[\"{}\"]", pal.id));
        let m2 = db
            .insert_message(NewMessage {
                conversation_id: dm.id.clone(),
                channel: "sms".into(),
                direction: "out".into(),
                body: "second".into(),
                external_id: "mail:42".into(),
                created_at: Some("2026-01-02T00:00:00.000Z".into()),
                participants: Some(vec![]),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(m2.participants, "[]");
        assert!(db.has_external_id("mail:42").unwrap());
        assert!(!db.has_external_id("mail:43").unwrap());

        let all = db.list_messages(&dm.id, 100, None).unwrap();
        assert_eq!(all[0].body, "second"); // newest first
        let before = db
            .list_messages(&dm.id, 100, Some("2026-01-02T00:00:00.000Z"))
            .unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].body, "first");

        db.insert_attachment(&m1.id, "a.txt", "text/plain", 3)
            .unwrap();
        let feed = db
            .list_email_messages("2025-01-01T00:00:00.000Z", 50)
            .unwrap();
        assert_eq!(feed.len(), 1); // sms excluded
        assert_eq!(feed[0].has_attachments, 1);

        let n = db
            .insert_notes_mail(
                "7",
                Some("<x@y>"),
                Some("Title"),
                Some("# body"),
                None,
                "2026-01-01T00:00:00.000Z",
            )
            .unwrap();
        assert!(db.has_notes_mail_uid("7").unwrap());
        // Re-insert same uid: ignored, original row kept.
        db.insert_notes_mail(
            "7",
            None,
            Some("Other"),
            None,
            None,
            "2026-01-03T00:00:00.000Z",
        )
        .unwrap();
        let notes = db.list_notes_mail("2025-01-01T00:00:00.000Z", 50).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].id, n.id);
        assert_eq!(notes[0].subject, "Title");
    }

    #[test]
    fn attachments_appointments_and_deletion() {
        let db = Db::open_in_memory().unwrap();
        let pal = person(&db, "Pal");
        let sam = person(&db, "Sam");
        let group = db
            .create_group("G", &[pal.id.clone(), sam.id.clone()], "")
            .unwrap();
        let dm = db.dm_for(&pal.id).unwrap();
        let m = db
            .insert_message(NewMessage {
                conversation_id: dm.id.clone(),
                channel: "email".into(),
                direction: "in".into(),
                body: "files".into(),
                ..Default::default()
            })
            .unwrap();
        let a1 = db
            .insert_attachment(&m.id, "100%_done.pdf", "application/pdf", 10)
            .unwrap();
        db.insert_attachment(&m.id, "100x_done.pdf", "application/pdf", 10)
            .unwrap();
        assert_eq!(
            db.get_attachment(&a1.id).unwrap().unwrap().filename,
            "100%_done.pdf"
        );
        assert_eq!(
            db.list_attachments_for_messages(&[m.id.clone()])
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            db.list_conversation_attachments(&dm.id, 30).unwrap().len(),
            2
        );
        // LIKE wildcards in the query match literally.
        let found = db
            .search_conversation_attachments(&dm.id, "100%_done", 90, 30)
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].attachment.id, a1.id);

        let appt = db
            .insert_appointment(NewAppointment {
                conversation_id: dm.id.clone(),
                message_id: Some(m.id.clone()),
                uid: Some("evt-1".into()),
                title: "Lunch".into(),
                starts_at: "2026-01-05T12:00:00.000Z".into(),
                ends_at: "2026-01-05T13:00:00.000Z".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(appt.status, "sent");
        assert_eq!(
            db.get_appointment_by_uid("evt-1").unwrap().unwrap().id,
            appt.id
        );
        assert!(db.get_appointment_by_uid("").unwrap().is_none());
        assert_eq!(
            db.get_appointments_for_messages(&[m.id.clone()])
                .unwrap()
                .get(&m.id)
                .unwrap()
                .id,
            appt.id
        );
        // Sweep: unresponded + old -> removed, hidden from diary.
        assert_eq!(
            db.sweep_stale_appointments(Some("2999-01-01T00:00:00.000Z"))
                .unwrap(),
            1
        );
        assert!(db.list_appointments(&dm.id).unwrap().is_empty());
        assert_eq!(
            db.get_appointment(&appt.id).unwrap().unwrap().status,
            "removed"
        );

        // delete_contact: DM data goes (attachment ids returned), group
        // membership removed but group survives.
        let removed = db.delete_contact(&pal.id).unwrap();
        assert_eq!(removed.len(), 2);
        assert!(db.get_conversation(&dm.id).unwrap().is_none());
        assert!(db.get_conversation(&group.id).unwrap().is_some());
        assert_eq!(db.conversation_members(&group.id).unwrap().len(), 1);
        assert!(db.get_contact(&pal.id).unwrap().is_none());
    }

    #[test]
    fn poisoned_connection_lock_recovers_and_rolls_back() {
        let db = std::sync::Arc::new(Db::open_in_memory().unwrap());
        let db2 = std::sync::Arc::clone(&db);
        // Panic while holding the connection inside an open
        // transaction: the lock poisons and the transaction is left
        // dangling, exactly like a panicking promote handler.
        let panicked = std::thread::spawn(move || {
            let _ = db2.with_conn(|conn| -> Result<()> {
                conn.execute_batch("BEGIN IMMEDIATE")?;
                conn.execute(
                    "INSERT INTO kv (key, value) VALUES ('poison', 'x')",
                    [],
                )?;
                panic!("boom inside transaction");
            });
        })
        .join();
        assert!(panicked.is_err());
        // Next caller recovers the lock, the dangling transaction is
        // rolled back (insert gone), and the DB is fully usable.
        assert_eq!(db.kv_get("poison").unwrap(), "");
        db.kv_set("after", "ok").unwrap();
        assert_eq!(db.kv_get("after").unwrap(), "ok");
    }

    #[test]
    fn kv_roundtrip() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(db.kv_get("missing").unwrap(), "");
        db.kv_set("k", "v1").unwrap();
        db.kv_set("k", "v2").unwrap();
        assert_eq!(db.kv_get("k").unwrap(), "v2");
    }
}

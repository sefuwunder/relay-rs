//! Route dispatch. Unit 1 (scaffold): `GET /api/status` plus the static
//! file / SPA-fallback tail of server.ts, behavior-verbatim:
//!
//! - `/` serves `public/index.html`; other paths serve `public<path>` when
//!   the file exists (any method — the TS falls through to static for
//!   unmatched routes), with `Cache-Control: no-cache`.
//! - Unknown non-`/api/` paths serve `public/index.html` (SPA fallback).
//! - Unknown `/api/` paths are `404 {"error":"not found"}`.
//!
//! Later units add the API routes above the static tail, in TS order.

use crate::config::{Settings, MAX_PEOPLE};
use crate::db::Db;
use crate::http::{Request, Response};
use serde::Serialize;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

/// `lastPoll` in server.ts.
#[derive(Clone, Debug, Default, Serialize)]
pub struct LastPoll {
    pub mail: Option<String>,
    pub matrix: Option<String>,
    #[serde(rename = "mailError")]
    pub mail_error: Option<String>,
    #[serde(rename = "matrixError")]
    pub matrix_error: Option<String>,
}

/// `sentCache` in server.ts (5-minute harvest cache).
#[derive(Clone, Debug)]
pub struct SentCache {
    pub at_ms: i64,
    /// (name, email, count)
    pub contacts: Vec<(String, String, i64)>,
}

/// One `smsCache` conversation (the TS cache type omits `replyTo`, but
/// the harvested objects carry it and the route spreads it out).
#[derive(Clone, Debug)]
pub struct SmsConversation {
    pub number: String,
    pub name: String,
    pub count: i64,
    pub last_date: String,
    /// (messageId, from, subject)
    pub reply_to: Option<(String, String, String)>,
}

/// `smsCache` in server.ts (5-minute harvest cache).
#[derive(Clone, Debug)]
pub struct SmsCache {
    pub at_ms: i64,
    pub conversations: Vec<SmsConversation>,
    pub scanned: i64,
}

pub struct AppState {
    pub public_dir: PathBuf,
    pub data_dir: PathBuf,
    pub settings: RwLock<Settings>,
    pub last_poll: Mutex<LastPoll>,
    pub sent_cache: Mutex<Option<SentCache>>,
    pub sms_cache: Mutex<Option<SmsCache>>,
    /// Opened at boot by main (schema + migrations, like openDb). None in
    /// tests that only exercise static/status against fixture dirs.
    pub db: Option<Arc<Db>>,
}

impl AppState {
    pub fn new(public_dir: PathBuf, data_dir: PathBuf, settings: Settings) -> AppState {
        AppState {
            public_dir,
            data_dir,
            settings: RwLock::new(settings),
            last_poll: Mutex::new(LastPoll::default()),
            sent_cache: Mutex::new(None),
            sms_cache: Mutex::new(None),
            db: None,
        }
    }

    pub fn with_db(mut self, db: Db) -> AppState {
        self.db = Some(Arc::new(db));
        self
    }

    pub fn config_path(&self) -> PathBuf {
        self.data_dir.join("config.json")
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("relay.db")
    }
}

/// `contentType()` in server.ts — case-sensitive suffix checks, verbatim.
pub fn content_type(path: &str) -> &'static str {
    if path.ends_with(".html") {
        "text/html"
    } else if path.ends_with(".js") {
        "text/javascript"
    } else if path.ends_with(".css") {
        "text/css"
    } else if path.ends_with(".svg") {
        "image/svg+xml"
    } else {
        "application/octet-stream"
    }
}

/// `countActiveContacts()` against an existing DB file, read-only.
/// Fallback for states built without an opened Db (tests); main always
/// opens the DB at boot and status counts through it.
pub fn count_active_contacts(db_path: &Path) -> Result<i64, String> {
    if !db_path.exists() {
        return Ok(0);
    }
    let conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    conn.query_row(
        "SELECT COUNT(*) FROM contacts WHERE archived = 0",
        [],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

#[derive(Serialize)]
struct StatusResponse {
    smtp: bool,
    imap: bool,
    matrix: bool,
    google: bool,
    contacts: i64,
    #[serde(rename = "maxPeople")]
    max_people: i64,
    #[serde(rename = "lastPoll")]
    last_poll: LastPoll,
}

fn status(state: &AppState) -> Response {
    let counted = match &state.db {
        Some(db) => db.count_active_contacts().map_err(|e| e.0),
        None => count_active_contacts(&state.db_path()),
    };
    let contacts = match counted {
        Ok(n) => n,
        Err(e) => return Response::error(500, &e),
    };
    let settings = state.settings.read().expect("settings lock");
    let body = StatusResponse {
        smtp: settings.smtp_ready(),
        imap: settings.imap_ready(),
        matrix: settings.matrix_ready(),
        google: settings.google_ready(),
        contacts,
        max_people: MAX_PEOPLE,
        last_poll: state.last_poll.lock().expect("last_poll lock").clone(),
    };
    Response::json(200, &body)
}

/// Serve `public_dir/<rel>` if it is a regular file inside `public_dir`.
/// The TS builds `"public" + path` after `new URL()` normalization, so dot
/// segments never reach the filesystem; the canonical-prefix check here is
/// the same guarantee for symlinks.
fn serve_static(state: &AppState, rel: &str) -> Option<Response> {
    let candidate = state.public_dir.join(rel.trim_start_matches('/'));
    let canonical = candidate.canonicalize().ok()?;
    let public_canonical = state.public_dir.canonicalize().ok()?;
    if !canonical.starts_with(&public_canonical) || !canonical.is_file() {
        return None;
    }
    match fs::read(&canonical) {
        Ok(bytes) => {
            Some(Response::new(200, content_type(rel), bytes).header("Cache-Control", "no-cache"))
        }
        Err(e) => Some(Response::error(500, &e.to_string())),
    }
}

pub fn handle(state: &AppState, req: &Request) -> Response {
    let path = req.path.as_str();
    let method = req.method.as_str();

    // ----- status -----
    if path == "/api/status" && method == "GET" {
        return status(state);
    }

    // ----- API routes (server.rs, TS order) -----
    if let Some(resp) = crate::server::handle_api(state, req) {
        return resp;
    }

    // ----- static (tail of the TS fetch handler, verbatim order) -----
    let file_rel = if path == "/" { "/index.html" } else { path };
    if let Some(resp) = serve_static(state, file_rel) {
        return resp;
    }
    if !path.starts_with("/api/") {
        if let Some(resp) = serve_static(state, "/index.html") {
            return resp;
        }
    }
    Response::error(404, "not found")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("relay-rs-app-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fixture(tag: &str) -> (PathBuf, AppState) {
        let root = temp_dir(tag);
        let public = root.join("public");
        let data = root.join("data");
        fs::create_dir_all(&public).unwrap();
        fs::create_dir_all(&data).unwrap();
        fs::write(public.join("index.html"), "<html>relay</html>").unwrap();
        fs::write(public.join("app.js"), "console.log(1)").unwrap();
        fs::write(public.join("style.css"), "body{}").unwrap();
        let state = AppState::new(public, data, Settings::default());
        (root, state)
    }

    fn req(method: &str, path: &str) -> Request {
        Request {
            method: method.to_string(),
            path: path.to_string(),
            query: String::new(),
            version: (1, 1),
            headers: vec![],
            body: vec![],
        }
    }

    fn body_json(resp: &Response) -> serde_json::Value {
        serde_json::from_slice(&resp.body).unwrap()
    }

    #[test]
    fn content_types_verbatim() {
        assert_eq!(content_type("/index.html"), "text/html");
        assert_eq!(content_type("/app.js"), "text/javascript");
        assert_eq!(content_type("/style.css"), "text/css");
        assert_eq!(content_type("/icon.svg"), "image/svg+xml");
        assert_eq!(content_type("/photo.png"), "application/octet-stream");
        // TS endsWith is case-sensitive.
        assert_eq!(content_type("/INDEX.HTML"), "application/octet-stream");
    }

    #[test]
    fn status_shape_and_defaults() {
        let (root, state) = fixture("status");
        let resp = handle(&state, &req("GET", "/api/status"));
        assert_eq!(resp.status, 200);
        assert_eq!(
            body_json(&resp),
            json!({
                "smtp": false, "imap": false, "matrix": false, "google": false,
                "contacts": 0, "maxPeople": 8,
                "lastPoll": {"mail": null, "matrix": null, "mailError": null, "matrixError": null}
            })
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn status_counts_active_contacts_readonly() {
        let (root, state) = fixture("count");
        {
            let conn = rusqlite::Connection::open(state.db_path()).unwrap();
            conn.execute_batch(
                "CREATE TABLE contacts (id TEXT PRIMARY KEY, archived INTEGER NOT NULL DEFAULT 0);
                 INSERT INTO contacts VALUES ('a', 0), ('b', 0), ('c', 1);",
            )
            .unwrap();
        }
        assert_eq!(count_active_contacts(&state.db_path()).unwrap(), 2);
        let resp = handle(&state, &req("GET", "/api/status"));
        assert_eq!(body_json(&resp)["contacts"], json!(2));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn static_and_spa_fallback() {
        let (root, state) = fixture("static");
        let resp = handle(&state, &req("GET", "/"));
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"<html>relay</html>");
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Cache-Control" && v == "no-cache"));

        let resp = handle(&state, &req("GET", "/app.js"));
        assert_eq!(resp.body, b"console.log(1)");
        assert!(resp
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "text/javascript"));

        // Unknown non-api path -> SPA fallback; "/api" without trailing
        // slash is non-api to the TS startsWith check too.
        assert_eq!(
            handle(&state, &req("GET", "/conversations/abc")).body,
            b"<html>relay</html>"
        );
        assert_eq!(
            handle(&state, &req("GET", "/api")).body,
            b"<html>relay</html>"
        );

        // Unknown api path -> 404 json; wrong method on status falls
        // through to the same 404 (no static file named that).
        let resp = handle(&state, &req("GET", "/api/nope"));
        assert_eq!(resp.status, 404);
        assert_eq!(body_json(&resp), json!({"error": "not found"}));
        assert_eq!(handle(&state, &req("POST", "/api/status")).status, 404);

        // Unmatched methods still serve static files (TS fall-through).
        assert_eq!(handle(&state, &req("POST", "/app.js")).status, 200);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn static_cannot_escape_public() {
        let (root, state) = fixture("escape");
        fs::write(root.join("secret.txt"), "nope").unwrap();
        // Normalized path (http::split_target already resolved ".."), and a
        // direct attempt both stay inside public/ or fall back to index.
        let resp = handle(&state, &req("GET", "/../secret.txt"));
        assert_ne!(resp.body, b"nope");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("secret.txt"), state.public_dir.join("link.txt"))
                .unwrap();
            let resp = handle(&state, &req("GET", "/link.txt"));
            assert_ne!(resp.body, b"nope");
        }
        let _ = fs::remove_dir_all(&root);
    }
}

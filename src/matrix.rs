//! Minimal Matrix client-server API wrapper for Relay — port of
//! `src/matrix.ts`. Sending: PUT /rooms/{roomId}/send/m.room.message/{txnId}
//! Receiving: GET /sync long-poll, filtered to m.room.message text events.
//!
//! Deviations, both in hang/robustness corners: the TS sets no timeout on
//! send/validate/rooms (only /sync aborts, at timeoutMs + 10s, kept
//! verbatim); here those cap at 30s so a silent homeserver cannot pin a
//! thread. And a 200 /sync whose body is not a JSON object throws in the
//! TS (`r.next_batch` on null); here it is a MatrixError with status 0.
//! The access token only ever travels in the Authorization header — never
//! in errors or logs.

use crate::config::Settings;
use crate::db::now_millis;
use crate::fetch::{
    encode_uri_component, fetch, js_number, js_string, js_string_or_empty, js_truthy,
    url_search_params, FetchErrorKind, Request,
};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug)]
pub struct MatrixError {
    pub status: i64,
    pub message: String,
}

impl std::fmt::Display for MatrixError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for MatrixError {}

fn merr<T>(status: i64, message: impl Into<String>) -> Result<T, MatrixError> {
    Err(MatrixError {
        status,
        message: message.into(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct MatrixConfig {
    /// e.g. https://matrix.org
    pub homeserver: String,
    /// user access token
    pub token: String,
    /// e.g. @you:matrix.org — used to skip our own echoed messages
    pub user_id: Option<String>,
}

impl MatrixConfig {
    pub fn from_settings(s: &Settings) -> MatrixConfig {
        let user_id = s.string("matrix", "userId");
        MatrixConfig {
            homeserver: s.string("matrix", "homeserver").to_string(),
            token: s.string("matrix", "token").to_string(),
            user_id: if user_id.is_empty() {
                None
            } else {
                Some(user_id.to_string())
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MatrixMessage {
    pub event_id: String,
    pub room_id: String,
    pub sender: String,
    pub body: String,
    pub ts: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncResult {
    pub next_batch: String,
    pub messages: Vec<MatrixMessage>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MatrixRoom {
    pub id: String,
    pub name: String,
}

const TIMEOUT_MS: u64 = 30_000;

/// `cfg.homeserver.replace(/\/+$/, "")`
fn base(cfg: &MatrixConfig) -> &str {
    cfg.homeserver.trim_end_matches('/')
}

/// Internal failure: /sync must tell its abort apart from real errors
/// (the TS AbortError branch); other callers flatten both.
enum MxFail {
    Timeout,
    Error(MatrixError),
}

impl From<MatrixError> for MxFail {
    fn from(e: MatrixError) -> MxFail {
        MxFail::Error(e)
    }
}

struct MxResponse {
    /// Parsed JSON body, None when the body was not JSON (TS: null).
    json: Option<Value>,
    /// Raw body, for /sync's order-preserving parse.
    raw: Vec<u8>,
}

fn mx_fetch(
    cfg: &MatrixConfig,
    path: &str,
    method: &str,
    body: Option<Vec<u8>>,
    timeout_ms: u64,
) -> Result<MxResponse, MxFail> {
    if cfg.homeserver.is_empty() || cfg.token.is_empty() {
        return Err(MatrixError {
            status: 400,
            message: "Matrix is not configured — add it in Settings".to_string(),
        }
        .into());
    }
    let req = Request {
        method: method.to_string(),
        headers: vec![
            ("Authorization".to_string(), format!("Bearer {}", cfg.token)),
            ("Content-Type".to_string(), "application/json".to_string()),
        ],
        body,
    };
    let res = fetch(&format!("{}{path}", base(cfg)), &req, timeout_ms).map_err(|e| {
        if e.kind == FetchErrorKind::Timeout {
            MxFail::Timeout
        } else {
            MxFail::Error(MatrixError {
                status: 0,
                message: format!("Matrix homeserver not reachable — {}", e.message),
            })
        }
    })?;
    let json = res.json();
    if !res.ok() {
        // body?.error || body?.errcode || `HTTP ${res.status}`
        let field = |name: &str| {
            json.as_ref()
                .and_then(|j| j.get(name))
                .filter(|v| js_truthy(Some(v)))
        };
        let msg = match field("error").or_else(|| field("errcode")) {
            Some(v) => js_string(v),
            None => format!("HTTP {}", res.status),
        };
        return Err(MatrixError {
            status: res.status as i64,
            message: format!("Matrix: {msg}"),
        }
        .into());
    }
    Ok(MxResponse {
        json,
        raw: res.body,
    })
}

/// Flatten an MxFail for callers without an abort branch: a timeout is
/// just another unreachable homeserver.
fn flatten<T>(r: Result<T, MxFail>) -> Result<T, MatrixError> {
    match r {
        Ok(v) => Ok(v),
        Err(MxFail::Error(e)) => Err(e),
        Err(MxFail::Timeout) => merr(
            0,
            "Matrix homeserver not reachable — The operation timed out.",
        ),
    }
}

/// `Math.random().toString(36).slice(2, 10)` — 8 base36 chars.
fn rand_base36_8() -> String {
    crate::smtp::rand_base36(8)
}

/// Send a plain-text message to a room. Returns the event id.
pub fn matrix_send(cfg: &MatrixConfig, room_id: &str, text: &str) -> Result<String, MatrixError> {
    let txn_id = format!("relay-{}-{}", now_millis(), rand_base36_8());
    // JSON.stringify({ msgtype: "m.text", body: text }), key order kept.
    let body = format!(
        "{{\"msgtype\":\"m.text\",\"body\":{}}}",
        serde_json::to_string(text).expect("string serializes")
    );
    let r = flatten(mx_fetch(
        cfg,
        &format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.message/{txn_id}",
            encode_uri_component(room_id)
        ),
        "PUT",
        Some(body.into_bytes()),
        TIMEOUT_MS,
    ))?;
    let event_id = r.json.as_ref().and_then(|j| j.get("event_id"));
    if !js_truthy(event_id) {
        return merr(0, "Matrix send returned no event id");
    }
    Ok(js_string(event_id.unwrap()))
}

/// /sync body with join-room order preserved (JS Object.keys order;
/// serde_json's Map would sort). Everything else stays generic Value.
mod sync_body {
    use serde::de::{MapAccess, Visitor};
    use serde::{Deserialize, Deserializer};
    use serde_json::Value;
    use std::fmt;

    #[derive(Deserialize)]
    pub struct SyncBody {
        pub next_batch: Option<Value>,
        pub rooms: Option<Rooms>,
    }

    #[derive(Deserialize)]
    pub struct Rooms {
        pub join: Option<JoinRooms>,
    }

    pub struct JoinRooms(pub Vec<(String, Value)>);

    impl<'de> Deserialize<'de> for JoinRooms {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct V;
            impl<'de> Visitor<'de> for V {
                type Value = JoinRooms;
                fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                    f.write_str("a map of joined rooms")
                }
                fn visit_map<A>(self, mut access: A) -> Result<JoinRooms, A::Error>
                where
                    A: MapAccess<'de>,
                {
                    let mut rooms = Vec::new();
                    while let Some((k, v)) = access.next_entry::<String, Value>()? {
                        rooms.push((k, v));
                    }
                    Ok(JoinRooms(rooms))
                }
            }
            deserializer.deserialize_map(V)
        }
    }
}

/// Long-poll /sync. Returns the next batch token plus inbound text
/// messages. A client-side abort (timeoutMs + 10s) returns an empty
/// batch with the same `since`, exactly as the TS does.
pub fn matrix_sync(
    cfg: &MatrixConfig,
    since: Option<&str>,
    timeout_ms: i64,
) -> Result<SyncResult, MatrixError> {
    let mut params: Vec<(&str, String)> = vec![("timeout", timeout_ms.to_string())];
    if let Some(s) = since.filter(|s| !s.is_empty()) {
        params.push(("since", s.to_string()));
    }
    let query = url_search_params(
        &params
            .iter()
            .map(|(k, v)| (*k, v.as_str()))
            .collect::<Vec<_>>(),
    );
    // AbortController at timeoutMs + 10000 (setTimeout clamps negatives).
    let abort_ms = (timeout_ms + 10_000).max(0) as u64;
    let r = match mx_fetch(
        cfg,
        &format!("/_matrix/client/v3/sync?{query}"),
        "GET",
        None,
        abort_ms,
    ) {
        Ok(r) => r,
        Err(MxFail::Timeout) => {
            return Ok(SyncResult {
                next_batch: since.unwrap_or("").to_string(),
                messages: Vec::new(),
            })
        }
        Err(MxFail::Error(e)) => return Err(e),
    };
    // The TS dereferences r.next_batch unguarded: a null/non-JSON body
    // throws. Anything else (object, array, string…) reads undefined.
    let parsed: Option<sync_body::SyncBody> = serde_json::from_slice(&r.raw).ok();
    let (next_batch_v, join) = match (&r.json, parsed) {
        (None, _) | (Some(Value::Null), _) => {
            return merr(0, "Matrix sync returned no next batch token");
        }
        (_, Some(body)) => (
            body.next_batch,
            body.rooms.and_then(|rooms| rooms.join).map(|j| j.0),
        ),
        // JSON but not an object shape (array/string/number/bool):
        // r.rooms and r.next_batch are both undefined.
        (_, None) => (None, None),
    };
    let mut messages = Vec::new();
    for (room_id, room) in join.unwrap_or_default() {
        let events = room
            .get("timeline")
            .and_then(|t| t.get("events"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for ev in &events {
            if ev.get("type").and_then(Value::as_str) != Some("m.room.message") {
                continue;
            }
            let body = ev.get("content").and_then(|c| c.get("body"));
            let Some(body) = body.and_then(Value::as_str).filter(|b| !b.is_empty()) else {
                continue;
            };
            // Skip our own echo.
            if let Some(user_id) = cfg.user_id.as_deref().filter(|u| !u.is_empty()) {
                if ev.get("sender").and_then(Value::as_str) == Some(user_id) {
                    continue;
                }
            }
            let ts_v = ev.get("origin_server_ts");
            let ts = if js_truthy(ts_v) {
                js_number(ts_v.unwrap())
            } else {
                now_millis() as f64
            };
            messages.push(MatrixMessage {
                event_id: js_string_or_empty(ev.get("event_id")),
                room_id: room_id.clone(),
                sender: js_string_or_empty(ev.get("sender")),
                body: body.to_string(),
                ts,
            });
        }
    }
    // String(r.next_batch || since || "")
    let next_batch = if js_truthy(next_batch_v.as_ref()) {
        js_string(next_batch_v.as_ref().unwrap())
    } else {
        since.unwrap_or("").to_string()
    };
    Ok(SyncResult {
        next_batch,
        messages,
    })
}

/// Validate the token by fetching our own profile user id.
pub fn validate_matrix(cfg: &MatrixConfig) -> Result<String, MatrixError> {
    let r = flatten(mx_fetch(
        cfg,
        "/_matrix/client/v3/account/whoami",
        "GET",
        None,
        TIMEOUT_MS,
    ))?;
    let user_id = r.json.as_ref().and_then(|j| j.get("user_id"));
    if !js_truthy(user_id) {
        return merr(0, "Matrix token validation returned no user id");
    }
    Ok(js_string(user_id.unwrap()))
}

/// List rooms the token's user has joined (id + display name) — for
/// picking a DM room. At most 100; a room without a name event (or whose
/// state fetch fails for any reason) lists under its id.
pub fn matrix_rooms(cfg: &MatrixConfig) -> Result<Vec<MatrixRoom>, MatrixError> {
    let r = flatten(mx_fetch(
        cfg,
        "/_matrix/client/v3/joined_rooms",
        "GET",
        None,
        TIMEOUT_MS,
    ))?;
    let ids: Vec<String> = match r.json.as_ref().and_then(|j| j.get("joined_rooms")) {
        Some(Value::Array(items)) => items.iter().map(js_string).collect(),
        // JS: a string's .slice(0, 100) then for..of iterates characters.
        Some(Value::String(s)) => s.chars().map(|c| c.to_string()).collect(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for id in ids.into_iter().take(100) {
        let mut name = id.clone();
        if let Ok(st) = mx_fetch(
            cfg,
            &format!(
                "/_matrix/client/v3/rooms/{}/state/m.room.name/",
                encode_uri_component(&id)
            ),
            "GET",
            None,
            TIMEOUT_MS,
        ) {
            let n = st.json.as_ref().and_then(|j| j.get("name"));
            if js_truthy(n) {
                name = js_string(n.unwrap());
            }
        }
        out.push(MatrixRoom { id, name });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Stub homeserver recording requests; routes by path prefix.
    fn stub_server() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let seen = seen2.clone();
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut request = String::new();
                    let mut content_length = 0usize;
                    loop {
                        let mut line = String::new();
                        match reader.read_line(&mut line) {
                            Ok(0) => break,
                            Ok(_) => {
                                if let Some((n, v)) = line.split_once(':') {
                                    if n.trim().eq_ignore_ascii_case("content-length") {
                                        content_length = v.trim().parse().unwrap_or(0);
                                    }
                                }
                                request.push_str(&line);
                                if line.trim().is_empty() {
                                    break;
                                }
                            }
                            Err(_) => break,
                        }
                    }
                    if content_length > 0 {
                        let mut body = vec![0u8; content_length];
                        let _ = reader.read_exact(&mut body);
                        request.push_str(&String::from_utf8_lossy(&body));
                    }
                    let target = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    seen.lock().unwrap().push(request);
                    let (status, body) = if target.contains("/send/m.room.message/") {
                        if target.contains("badroom") {
                            (403, r#"{"errcode":"M_FORBIDDEN","error":"You are not in this room"}"#)
                        } else if target.contains("noroom") {
                            (200, r#"{}"#)
                        } else {
                            (200, r#"{"event_id":"$ev1:example.org"}"#)
                        }
                    } else if target.contains("/sync") {
                        if target.contains("since=slow") {
                            std::thread::sleep(std::time::Duration::from_millis(1500));
                            (200, r#"{"next_batch":"s2","rooms":{"join":{}}}"#)
                        } else {
                            (200, SYNC_BODY)
                        }
                    } else if target.contains("/account/whoami") {
                        (200, r#"{"user_id":"@you:example.org"}"#)
                    } else if target.contains("/joined_rooms") {
                        (200, r#"{"joined_rooms":["!named:example.org","!plain:example.org"]}"#)
                    } else if target.contains("/state/m.room.name/") {
                        if target.contains("named") {
                            (200, r#"{"name":"Family"}"#)
                        } else {
                            (404, r#"{"errcode":"M_NOT_FOUND","error":"no name"}"#)
                        }
                    } else {
                        (404, r#"{"errcode":"M_UNRECOGNIZED"}"#)
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (format!("http://127.0.0.1:{port}"), seen)
    }

    // Two rooms in non-sorted order, own echo, non-text and empty bodies.
    const SYNC_BODY: &str = r#"{"next_batch":"s1","rooms":{"join":{
        "!zeta:example.org":{"timeline":{"events":[
            {"type":"m.room.message","event_id":"$1","sender":"@pal:example.org","origin_server_ts":1700000000000,"content":{"msgtype":"m.text","body":"hi from zeta"}},
            {"type":"m.room.message","event_id":"$2","sender":"@you:example.org","origin_server_ts":1700000001000,"content":{"msgtype":"m.text","body":"own echo"}},
            {"type":"m.room.member","event_id":"$3","sender":"@pal:example.org","content":{"membership":"join"}}
        ]}},
        "!alpha:example.org":{"timeline":{"events":[
            {"type":"m.room.message","event_id":"$4","sender":"@pal:example.org","content":{"msgtype":"m.text","body":""}},
            {"type":"m.room.message","sender":"@pal:example.org","origin_server_ts":0,"content":{"msgtype":"m.text","body":"second room"}}
        ]}}
    }}}"#;

    fn cfg(base: &str) -> MatrixConfig {
        MatrixConfig {
            homeserver: format!("{base}///"), // trailing slashes stripped
            token: "tok".to_string(),
            user_id: Some("@you:example.org".to_string()),
        }
    }

    #[test]
    fn send_validate_rooms() {
        let (base, seen) = stub_server();
        let c = cfg(&base);
        let event_id = matrix_send(&c, "!room:example.org", "hello \"there\"").unwrap();
        assert_eq!(event_id, "$ev1:example.org");
        {
            let seen = seen.lock().unwrap();
            let req = &seen[0];
            assert!(
                req.starts_with("PUT /_matrix/client/v3/rooms/!room%3Aexample.org/send/m.room.message/relay-"),
                "{req}"
            );
            assert!(req.contains("Authorization: Bearer tok"), "{req}");
            assert!(
                req.ends_with(r#"{"msgtype":"m.text","body":"hello \"there\""}"#),
                "{req}"
            );
        }
        // Error body: error beats errcode; status carried.
        let err = matrix_send(&c, "badroom", "x").unwrap_err();
        assert_eq!(err.status, 403);
        assert_eq!(err.message, "Matrix: You are not in this room");
        // 200 without event_id.
        let err = matrix_send(&c, "noroom", "x").unwrap_err();
        assert_eq!(err.status, 0);
        assert_eq!(err.message, "Matrix send returned no event id");

        assert_eq!(validate_matrix(&c).unwrap(), "@you:example.org");
        let rooms = matrix_rooms(&c).unwrap();
        assert_eq!(
            rooms,
            vec![
                MatrixRoom {
                    id: "!named:example.org".to_string(),
                    name: "Family".to_string()
                },
                MatrixRoom {
                    id: "!plain:example.org".to_string(),
                    name: "!plain:example.org".to_string()
                },
            ]
        );

        // Unconfigured: 400 before any fetch.
        let err = validate_matrix(&MatrixConfig::default()).unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(
            err.message,
            "Matrix is not configured — add it in Settings"
        );
        // Unreachable homeserver: status 0.
        let dead = MatrixConfig {
            homeserver: "http://127.0.0.1:1".to_string(),
            token: "tok".to_string(),
            user_id: None,
        };
        let err = validate_matrix(&dead).unwrap_err();
        assert_eq!(err.status, 0);
        assert!(
            err.message.starts_with("Matrix homeserver not reachable — "),
            "{}",
            err.message
        );
    }

    #[test]
    fn sync_filters_and_abort() {
        let (base, seen) = stub_server();
        let c = cfg(&base);
        let r = matrix_sync(&c, Some("s0"), 20_000).unwrap();
        assert_eq!(r.next_batch, "s1");
        // Room order is wire order (zeta before alpha), own echo and
        // non-text/empty events dropped, missing event_id is "".
        assert_eq!(r.messages.len(), 2);
        assert_eq!(r.messages[0].room_id, "!zeta:example.org");
        assert_eq!(r.messages[0].body, "hi from zeta");
        assert_eq!(r.messages[0].ts, 1_700_000_000_000.0);
        assert_eq!(r.messages[1].room_id, "!alpha:example.org");
        assert_eq!(r.messages[1].event_id, "");
        assert!(r.messages[1].ts > 1_700_000_000_000.0); // origin 0 -> now
        {
            let seen = seen.lock().unwrap();
            assert!(
                seen[0].starts_with("GET /_matrix/client/v3/sync?timeout=20000&since=s0 "),
                "{}",
                seen[0]
            );
        }
        // Abort: timeoutMs -9000 -> abort at 1000ms against a 1500ms
        // stub; returns the same since with no messages, no error.
        let r = matrix_sync(&c, Some("slow"), -9_000).unwrap();
        assert_eq!(r.next_batch, "slow");
        assert!(r.messages.is_empty());
    }
}

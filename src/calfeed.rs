//! Calendar feed (iCal secret-address) sync: fetch a VCALENDAR feed, match
//! its events to contacts, and build import previews — port of
//! `src/calfeed.ts`. Offline except for the single feed fetch the user
//! triggers manually. The feed URL is a secret: it is never logged, and
//! error messages never contain it.
//!
//! The TS uses `fetch`; here the HTTP/1.1 client is hand-rolled and HTTPS
//! goes through rustls + webpki-roots (the plan's TLS crates). We do not
//! advertise gzip, so a conforming server replies identity-encoded (Bun's
//! fetch decompresses transparently; a server that force-gzips regardless
//! of Accept-Encoding would need an inflate we don't carry).

use crate::db::{Contact, Db};
use crate::http::split_target;
use crate::ical::{expand_recurrence, parse_ics, CalEvent};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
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

// ---------- URL (the `new URL()` subset a feed address needs) ----------

#[derive(Clone, Debug)]
struct Url {
    scheme: String, // "http" | "https" (others rejected by caller)
    host: String,   // lowercased; IPv6 literals keep their brackets
    port: Option<u16>,
    path: String, // normalized, always starts with '/'
    query: Option<String>,
    userinfo: Option<String>,
}

impl Url {
    fn effective_port(&self) -> u16 {
        self.port
            .unwrap_or(if self.scheme == "https" { 443 } else { 80 })
    }
    fn host_header(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{p}", self.host),
            None => self.host.clone(),
        }
    }
    fn request_target(&self) -> String {
        match &self.query {
            Some(q) => format!("{}?{q}", self.path),
            None => self.path.clone(),
        }
    }
}

/// Strip tab/CR/LF anywhere and trim leading/trailing C0-or-space, as the
/// URL parser does before anything else.
fn clean_url_input(s: &str) -> String {
    let stripped: String = s.chars().filter(|c| !matches!(c, '\t' | '\r' | '\n')).collect();
    stripped
        .trim_matches(|c: char| (c as u32) <= 0x20)
        .to_string()
}

/// Parse an absolute URL. Only the shape is validated here; the caller
/// checks the scheme (so `ftp://…` gets its own error message, as in TS).
fn parse_url(raw: &str) -> Option<Url> {
    let s = clean_url_input(raw);
    let colon = s.find(':')?;
    let scheme = &s[..colon];
    if scheme.is_empty()
        || !scheme.chars().next().unwrap().is_ascii_alphabetic()
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let rest = &s[colon + 1..];
    if scheme != "http" && scheme != "https" {
        // Still a parseable URL in JS; hand back a shell for the scheme
        // check. (Opaque-path URLs never reach the fetch.)
        return Some(Url {
            scheme,
            host: String::new(),
            port: None,
            path: "/".to_string(),
            query: None,
            userinfo: None,
        });
    }
    // Special schemes: backslashes count as slashes outside the query.
    let (before_q, query) = match rest.split_once('?') {
        Some((a, q)) => (a.replace('\\', "/"), Some(q.split('#').next().unwrap_or("").to_string())),
        None => (
            rest.split('#').next().unwrap_or("").replace('\\', "/"),
            None,
        ),
    };
    let after_slashes = before_q.strip_prefix("//")?;
    let (authority, path) = match after_slashes.find('/') {
        Some(i) => (&after_slashes[..i], &after_slashes[i..]),
        None => (after_slashes, "/"),
    };
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u.to_string()), h),
        None => (None, authority),
    };
    let (host, port) = parse_hostport(hostport)?;
    if host.is_empty() {
        return None;
    }
    let port = port.filter(|p| {
        !((scheme == "http" && *p == 80) || (scheme == "https" && *p == 443))
    });
    let (path, _) = split_target(path);
    Some(Url {
        scheme,
        host,
        port,
        path: encode_path_spaces(&path),
        query,
        userinfo,
    })
}

fn parse_hostport(s: &str) -> Option<(String, Option<u16>)> {
    if let Some(rest) = s.strip_prefix('[') {
        let end = rest.find(']')?;
        let host = format!("[{}]", rest[..end].to_ascii_lowercase());
        let tail = &rest[end + 1..];
        if tail.is_empty() {
            return Some((host, None));
        }
        let port = tail.strip_prefix(':')?;
        return Some((host, Some(parse_port(port)?)));
    }
    match s.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() => {
            Some((check_host(host)?, Some(parse_port(port)?)))
        }
        Some((host, _)) => Some((check_host(host)?, None)),
        None => Some((check_host(s)?, None)),
    }
}

fn check_host(host: &str) -> Option<String> {
    // Forbidden host code points (URL spec) and spaces: `new URL` throws.
    if host
        .chars()
        .any(|c| (c as u32) <= 0x20 || matches!(c, '#' | '/' | ':' | '<' | '>' | '?' | '@' | '[' | '\\' | ']' | '^' | '|'))
    {
        return None;
    }
    Some(host.to_ascii_lowercase())
}

fn parse_port(s: &str) -> Option<u16> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let p: u32 = s.parse().ok()?;
    if p > 65535 {
        return None;
    }
    Some(p as u16)
}

fn encode_path_spaces(path: &str) -> String {
    path.replace(' ', "%20")
}

/// `new URL(loc, base)` for redirect Locations.
fn resolve_url(base: &Url, loc: &str) -> Option<Url> {
    let loc = clean_url_input(loc);
    if loc.is_empty() {
        return Some(base.clone());
    }
    // Absolute URL (has a scheme)?
    if let Some(colon) = loc.find(':') {
        let scheme = &loc[..colon];
        if !scheme.is_empty()
            && scheme.chars().next().unwrap().is_ascii_alphabetic()
            && scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            // A colon in the first path segment of a relative reference
            // would be a scheme to the URL parser too.
            && !loc[..colon].contains(['/', '?', '#'])
        {
            return parse_url(&loc);
        }
    }
    if loc.starts_with("//") || loc.starts_with("\\\\") {
        return parse_url(&format!("{}:{}", base.scheme, loc));
    }
    let mut out = base.clone();
    if let Some(q) = loc.strip_prefix('?') {
        out.query = Some(q.split('#').next().unwrap_or("").to_string());
        return Some(out);
    }
    if loc.starts_with('#') {
        return Some(out);
    }
    let (loc_path, query) = match loc.split_once('?') {
        Some((p, q)) => (p, Some(q.split('#').next().unwrap_or("").to_string())),
        None => (loc.split('#').next().unwrap_or(""), None),
    };
    let merged = if loc_path.starts_with('/') || loc_path.starts_with('\\') {
        loc_path.replace('\\', "/")
    } else {
        let dir = &base.path[..base.path.rfind('/').map(|i| i + 1).unwrap_or(1)];
        format!("{dir}{}", loc_path.replace('\\', "/"))
    };
    let (path, _) = split_target(&merged);
    out.path = encode_path_spaces(&path);
    out.query = query;
    Some(out)
}

// ---------- feed fetch ----------

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            // builder() picks the crate-feature crypto provider (ring, per
            // the settled lockfile); deprecated only in favor of naming it.
            #[allow(deprecated)]
            let mut config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            config.alpn_protocols = vec![b"http/1.1".to_vec()];
            Arc::new(config)
        })
        .clone()
}

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

struct FeedResponse {
    status: u16,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

const ERR_REACH: &str = "Couldn't reach the calendar feed — check the URL and your connection.";
const ERR_TIMEOUT: &str = "The calendar feed took too long to respond (15s timeout).";
const ERR_TOO_LARGE: &str = "The calendar feed is too large (over 5 MB).";

/// One HTTP(S) GET. Errors are the user-facing TS strings; the URL itself
/// is never included.
fn http_get(url: &Url, deadline: Instant) -> Result<FeedResponse, String> {
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    let io_err = |_: std::io::Error| {
        if Instant::now() >= deadline {
            ERR_TIMEOUT.to_string()
        } else {
            ERR_REACH.to_string()
        }
    };
    let host_for_dns = url
        .host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&url.host);
    let addrs: Vec<_> = (host_for_dns, url.effective_port())
        .to_socket_addrs()
        .map_err(|_| ERR_REACH.to_string())?
        .collect();
    if addrs.is_empty() {
        return Err(ERR_REACH.to_string());
    }
    let mut stream: Option<TcpStream> = None;
    let mut last_err: Option<std::io::Error> = None;
    for addr in &addrs {
        let timeout = remaining().ok_or_else(|| ERR_TIMEOUT.to_string())?;
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let tcp = match stream {
        Some(s) => s,
        None => return Err(io_err(last_err.unwrap())),
    };
    let timeout = remaining().ok_or_else(|| ERR_TIMEOUT.to_string())?;
    tcp.set_read_timeout(Some(timeout)).map_err(io_err)?;
    tcp.set_write_timeout(Some(timeout)).map_err(io_err)?;
    tcp.set_nodelay(true).ok();

    let mut boxed: Box<dyn ReadWrite> = if url.scheme == "https" {
        let server_name = rustls::pki_types::ServerName::try_from(host_for_dns.to_string())
            .map_err(|_| ERR_REACH.to_string())?;
        let conn = rustls::ClientConnection::new(tls_config(), server_name)
            .map_err(|_| ERR_REACH.to_string())?;
        Box::new(rustls::StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };

    let mut req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: relay-calendar/1.0\r\nAccept: text/calendar\r\nConnection: close\r\n",
        url.request_target(),
        url.host_header()
    );
    if let Some(userinfo) = &url.userinfo {
        // fetch() in Bun turns URL credentials into a Basic header.
        let decoded = crate::http::percent_decode(userinfo);
        req.push_str(&format!("Authorization: Basic {}\r\n", base64(decoded.as_bytes())));
    }
    req.push_str("\r\n");
    boxed.write_all(req.as_bytes()).map_err(io_err)?;
    boxed.flush().map_err(io_err)?;

    let mut reader = BufReader::new(boxed);
    // Status line + headers, capped.
    let mut header_bytes = 0usize;
    let mut read_line = |reader: &mut BufReader<Box<dyn ReadWrite>>| -> Result<String, String> {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(io_err)?;
        header_bytes += n;
        if header_bytes > 64 * 1024 {
            return Err(ERR_REACH.to_string());
        }
        Ok(line.trim_end_matches(['\r', '\n']).to_string())
    };
    let status_line = read_line(&mut reader)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .filter(|_| status_line.starts_with("HTTP/"))
        .ok_or_else(|| ERR_REACH.to_string())?;
    let mut headers: HashMap<String, String> = HashMap::new();
    loop {
        let line = read_line(&mut reader)?;
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers
                .entry(name.trim().to_ascii_lowercase())
                .or_insert_with(|| value.trim().to_string());
        }
    }
    // Redirects and errors don't need the body (TS reads it only on ok).
    if !(200..300).contains(&status) {
        return Ok(FeedResponse { status, headers, body: Vec::new() });
    }
    let body = read_body(&mut reader, &headers, deadline, &io_err)?;
    Ok(FeedResponse { status, headers, body })
}

trait ReadWrite: Read + Write {}
impl ReadWrite for TcpStream {}
impl ReadWrite for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {}

fn read_body(
    reader: &mut BufReader<Box<dyn ReadWrite>>,
    headers: &HashMap<String, String>,
    deadline: Instant,
    io_err: &dyn Fn(std::io::Error) -> String,
) -> Result<Vec<u8>, String> {
    let mut body: Vec<u8> = Vec::new();
    let push_capped = |body: &mut Vec<u8>, chunk: &[u8]| -> Result<(), String> {
        if body.len() + chunk.len() > FEED_MAX_BYTES {
            return Err(ERR_TOO_LARGE.to_string());
        }
        body.extend_from_slice(chunk);
        Ok(())
    };
    let chunked = headers
        .get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        loop {
            if Instant::now() >= deadline {
                return Err(ERR_TIMEOUT.to_string());
            }
            let mut line = String::new();
            reader.read_line(&mut line).map_err(io_err)?;
            let size_str = line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_str, 16)
                .map_err(|_| ERR_REACH.to_string())?;
            if size == 0 {
                // Trailer headers until the blank line.
                loop {
                    let mut trailer = String::new();
                    let n = reader.read_line(&mut trailer).map_err(io_err)?;
                    if n == 0 || trailer.trim().is_empty() {
                        break;
                    }
                }
                break;
            }
            let mut remaining = size;
            let mut buf = [0u8; 8192];
            while remaining > 0 {
                let want = remaining.min(buf.len());
                let n = reader.read(&mut buf[..want]).map_err(io_err)?;
                if n == 0 {
                    return Err(ERR_REACH.to_string());
                }
                push_capped(&mut body, &buf[..n])?;
                remaining -= n;
            }
            // Chunk-terminating CRLF.
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).map_err(io_err)?;
        }
        return Ok(body);
    }
    if let Some(len) = headers
        .get("content-length")
        .and_then(|v| v.trim().parse::<usize>().ok())
    {
        let mut remaining = len;
        let mut buf = [0u8; 8192];
        while remaining > 0 {
            if Instant::now() >= deadline {
                return Err(ERR_TIMEOUT.to_string());
            }
            let want = remaining.min(buf.len());
            let n = reader.read(&mut buf[..want]).map_err(io_err)?;
            if n == 0 {
                break;
            }
            push_capped(&mut body, &buf[..n])?;
            remaining -= n;
        }
        return Ok(body);
    }
    // Read to close.
    let mut buf = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return Err(ERR_TIMEOUT.to_string());
        }
        let n = reader.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        push_capped(&mut body, &buf[..n])?;
    }
    Ok(body)
}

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
    let mut current = first.clone();
    for _hop in 0..6 {
        let res = http_get(&current, deadline)?;
        if (300..400).contains(&res.status) {
            let loc = res
                .headers
                .get("location")
                .ok_or_else(|| "The calendar feed redirected without a destination.".to_string())?;
            let next = resolve_url(&current, loc)
                .ok_or_else(|| ERR_REACH.to_string())?;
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

    #[test]
    fn url_parse_and_resolve() {
        let u = parse_url("HTTPS://Example.COM:443/cal/feed.ics?x=1#frag").unwrap();
        assert_eq!(u.scheme, "https");
        assert_eq!(u.host, "example.com");
        assert_eq!(u.port, None); // default port dropped
        assert_eq!(u.path, "/cal/feed.ics");
        assert_eq!(u.query.as_deref(), Some("x=1"));
        assert!(parse_url("https://").is_none());
        assert!(parse_url("example.com/feed").is_none());
        assert!(parse_url("http://example.com:99999/").is_none());

        let base = parse_url("http://example.com/a/b/feed.ics?old=1").unwrap();
        let r = resolve_url(&base, "other.ics").unwrap();
        assert_eq!(r.path, "/a/b/other.ics");
        let r = resolve_url(&base, "../up.ics").unwrap();
        assert_eq!(r.path, "/a/up.ics");
        let r = resolve_url(&base, "//cdn.example.com/x.ics").unwrap();
        assert_eq!(r.host, "cdn.example.com");
        let r = resolve_url(&base, "?new=2").unwrap();
        assert_eq!(r.path, "/a/b/feed.ics");
        assert_eq!(r.query.as_deref(), Some("new=2"));
    }
}

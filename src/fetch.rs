//! Hand-rolled HTTP/1.1 client: the `fetch()` subset Relay's outbound
//! calls need (calendar feed, Matrix, Google, agent contacts).
//!
//! Extracted from `calfeed.rs` in the matrix/google unit so every caller
//! shares one URL parser, TLS setup, and body reader. HTTPS goes through
//! rustls + webpki-roots (the plan's TLS crates). We do not advertise
//! gzip, so a conforming server replies identity-encoded (Bun's fetch
//! decompresses transparently; a server that force-gzips regardless of
//! Accept-Encoding would need an inflate we don't carry).
//!
//! Redirects follow the fetch spec: 301/302 rewrite POST to GET, 303
//! rewrites everything but HEAD to GET, 307/308 preserve method and body,
//! `Authorization` is stripped cross-origin, and more than 20 redirects
//! is an error. The calendar feed keeps its own stricter loop (5 hops,
//! same scheme only) on top of [`fetch_once`].

use crate::http::{percent_decode, split_target};
use serde_json::Value;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// Default response-body cap for generic fetches. The TS has no cap; this
/// only stops a hostile/broken server from exhausting memory (a Matrix
/// initial /sync is the largest legitimate body and is far under this).
pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchErrorKind {
    InvalidUrl,
    UnsupportedScheme,
    Timeout,
    TooLarge,
    TooManyRedirects,
    Network,
}

#[derive(Clone, Debug)]
pub struct FetchError {
    pub kind: FetchErrorKind,
    pub message: String,
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for FetchError {}

fn ferr<T>(kind: FetchErrorKind, message: impl Into<String>) -> Result<T, FetchError> {
    Err(FetchError {
        kind,
        message: message.into(),
    })
}

#[derive(Clone, Debug)]
pub struct Request {
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
}

impl Request {
    pub fn get() -> Request {
        Request {
            method: "GET".to_string(),
            headers: Vec::new(),
            body: None,
        }
    }
    pub fn header(mut self, name: &str, value: &str) -> Request {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

#[derive(Clone, Debug)]
pub struct Response {
    pub status: u16,
    /// Header names lowercased, in wire order.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// `Headers.get`: repeated headers join with ", ".
    pub fn header(&self, name: &str) -> Option<String> {
        let name = name.to_ascii_lowercase();
        let vals: Vec<&str> = self
            .headers
            .iter()
            .filter(|(n, _)| *n == name)
            .map(|(_, v)| v.as_str())
            .collect();
        if vals.is_empty() {
            None
        } else {
            Some(vals.join(", "))
        }
    }
    /// `res.json()` — None when the body is not JSON (the TS catch).
    pub fn json(&self) -> Option<Value> {
        serde_json::from_slice(&self.body).ok()
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

// ---------- URL (the `new URL()` subset Relay's addresses need) ----------

#[derive(Clone, Debug)]
pub(crate) struct Url {
    pub(crate) scheme: String, // "http" | "https" (others rejected by caller)
    pub(crate) host: String,   // lowercased; IPv6 literals keep their brackets
    pub(crate) port: Option<u16>,
    pub(crate) path: String, // normalized, always starts with '/'
    pub(crate) query: Option<String>,
    pub(crate) userinfo: Option<String>,
}

impl Url {
    pub(crate) fn effective_port(&self) -> u16 {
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
    fn origin(&self) -> (String, String, u16) {
        (self.scheme.clone(), self.host.clone(), self.effective_port())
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
pub(crate) fn parse_url(raw: &str) -> Option<Url> {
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
        Some((a, q)) => (
            a.replace('\\', "/"),
            Some(q.split('#').next().unwrap_or("").to_string()),
        ),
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
    let port = port.filter(|p| !((scheme == "http" && *p == 80) || (scheme == "https" && *p == 443)));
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
        Some((host, port)) if !port.is_empty() => Some((check_host(host)?, Some(parse_port(port)?))),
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
pub(crate) fn resolve_url(base: &Url, loc: &str) -> Option<Url> {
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

// ---------- JS encoding helpers ----------

/// `encodeURIComponent`: everything but A-Za-z0-9 and - _ . ! ~ * ' ( )
/// is percent-encoded (UTF-8, uppercase hex).
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'!' | b'~' | b'*'
            | b'\'' | b'(' | b')' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// `new URLSearchParams(pairs).toString()`: the
/// application/x-www-form-urlencoded serializer (space is `+`; only
/// A-Za-z0-9 and * - . _ survive unencoded).
pub fn url_search_params(pairs: &[(&str, &str)]) -> String {
    fn enc(s: &str, out: &mut String) {
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                    out.push(b as char)
                }
                b' ' => out.push('+'),
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
    }
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        enc(k, &mut out);
        out.push('=');
        enc(v, &mut out);
    }
    out
}

// ---------- JS value coercions (JSON from the wire) ----------

/// JS truthiness of a JSON value.
pub(crate) fn js_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(_)) | Some(Value::Object(_)) => true,
    }
}

/// `String(v)` for a JSON value.
pub(crate) fn js_string(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => js_number_to_string(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .map(|i| if i.is_null() { String::new() } else { js_string(i) })
            .collect::<Vec<_>>()
            .join(","),
        Value::Object(_) => "[object Object]".to_string(),
    }
}

/// JS Number -> string: integers print bare, fractions use the shortest
/// round-trip decimal (Rust's f64 Display is also shortest-round-trip;
/// only exponent notation differs, for |x| >= 1e21 or tiny fractions,
/// which Relay's fields never carry).
pub(crate) fn js_number_to_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == 0.0 {
        return "0".to_string();
    }
    format!("{n}")
}

/// `Number(v)` for a JSON value (strings go through the JS grammar:
/// trimmed, "" is 0, hex/binary/octal prefixes, Infinity).
pub(crate) fn js_number(v: &Value) -> f64 {
    match v {
        Value::Null => 0.0,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        Value::Number(n) => n.as_f64().unwrap_or(f64::NAN),
        Value::String(s) => js_number_from_str(s),
        Value::Array(items) => js_number_from_str(&js_string(&Value::Array(items.clone()))),
        Value::Object(_) => f64::NAN,
    }
}

fn js_number_from_str(s: &str) -> f64 {
    let t = s.trim();
    if t.is_empty() {
        return 0.0;
    }
    if t == "Infinity" || t == "+Infinity" {
        return f64::INFINITY;
    }
    if t == "-Infinity" {
        return f64::NEG_INFINITY;
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0b", 2), ("0B", 2), ("0o", 8), ("0O", 8)] {
        if let Some(rest) = t.strip_prefix(prefix) {
            return u64::from_str_radix(rest, radix)
                .map(|v| v as f64)
                .unwrap_or(f64::NAN);
        }
    }
    // Rust's parser accepts "inf"/"NaN" spellings JS rejects.
    if t.chars().any(|c| c.is_ascii_alphabetic() && !matches!(c, 'e' | 'E')) {
        return f64::NAN;
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

/// `v || ""` then String(): the TS `String(x || "")` shape.
pub(crate) fn js_string_or_empty(v: Option<&Value>) -> String {
    if js_truthy(v) {
        js_string(v.unwrap())
    } else {
        String::new()
    }
}

// ---------- the client ----------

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

trait ReadWrite: Read + Write {}
impl ReadWrite for TcpStream {}
impl ReadWrite for rustls::StreamOwned<rustls::ClientConnection, TcpStream> {}

/// Whether `fetch_once` reads the body. The calendar feed only reads
/// 2xx bodies (its TS reads `res.text()` only on ok); everyone else
/// needs error bodies too.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyMode {
    Always,
    SuccessOnly,
}

/// One HTTP(S) request, no redirect following. `deadline` bounds the
/// whole exchange; `max_body` caps the response body when read.
pub(crate) fn fetch_once(
    url: &Url,
    req: &Request,
    deadline: Instant,
    max_body: Option<usize>,
    body_mode: BodyMode,
) -> Result<Response, FetchError> {
    if url.scheme != "http" && url.scheme != "https" {
        return ferr(
            FetchErrorKind::UnsupportedScheme,
            format!("unsupported protocol: {}:", url.scheme),
        );
    }
    for (name, value) in &req.headers {
        if name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return ferr(FetchErrorKind::Network, "invalid header");
        }
    }
    let remaining = || {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
    };
    let io_err = |e: std::io::Error| FetchError {
        kind: if Instant::now() >= deadline {
            FetchErrorKind::Timeout
        } else {
            FetchErrorKind::Network
        },
        message: if Instant::now() >= deadline {
            "The operation timed out.".to_string()
        } else {
            e.to_string()
        },
    };
    let timeout_err = || FetchError {
        kind: FetchErrorKind::Timeout,
        message: "The operation timed out.".to_string(),
    };

    let host_for_dns = url
        .host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(&url.host);
    let addrs: Vec<_> = (host_for_dns, url.effective_port())
        .to_socket_addrs()
        .map_err(|e| FetchError {
            kind: FetchErrorKind::Network,
            message: e.to_string(),
        })?
        .collect();
    if addrs.is_empty() {
        return ferr(FetchErrorKind::Network, "no addresses for host");
    }
    let mut stream: Option<TcpStream> = None;
    let mut last_err: Option<std::io::Error> = None;
    for addr in &addrs {
        let timeout = remaining().ok_or_else(timeout_err)?;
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
    let timeout = remaining().ok_or_else(timeout_err)?;
    tcp.set_read_timeout(Some(timeout)).map_err(io_err)?;
    tcp.set_write_timeout(Some(timeout)).map_err(io_err)?;
    tcp.set_nodelay(true).ok();

    let mut boxed: Box<dyn ReadWrite> = if url.scheme == "https" {
        let server_name = rustls::pki_types::ServerName::try_from(host_for_dns.to_string())
            .map_err(|_| FetchError {
                kind: FetchErrorKind::Network,
                message: "invalid server name".to_string(),
            })?;
        let conn = rustls::ClientConnection::new(tls_config(), server_name).map_err(|e| {
            FetchError {
                kind: FetchErrorKind::Network,
                message: e.to_string(),
            }
        })?;
        Box::new(rustls::StreamOwned::new(conn, tcp))
    } else {
        Box::new(tcp)
    };

    let has_header = |name: &str| {
        req.headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case(name))
    };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\n",
        req.method,
        url.request_target(),
        url.host_header()
    );
    if !has_header("user-agent") {
        head.push_str("User-Agent: relay/1.0\r\n");
    }
    if let Some(userinfo) = &url.userinfo {
        if !has_header("authorization") {
            // fetch() turns URL credentials into a Basic header.
            let decoded = percent_decode(userinfo);
            head.push_str(&format!(
                "Authorization: Basic {}\r\n",
                base64(decoded.as_bytes())
            ));
        }
    }
    for (name, value) in &req.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = &req.body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    boxed.write_all(head.as_bytes()).map_err(io_err)?;
    if let Some(body) = &req.body {
        boxed.write_all(body).map_err(io_err)?;
    }
    boxed.flush().map_err(io_err)?;

    let mut reader = BufReader::new(boxed);
    // Status line + headers, capped; interim 1xx responses are skipped.
    let (status, headers) = loop {
        let mut header_bytes = 0usize;
        let mut read_line = |reader: &mut BufReader<Box<dyn ReadWrite>>| -> Result<String, FetchError> {
            let mut line = String::new();
            let n = reader.read_line(&mut line).map_err(io_err)?;
            header_bytes += n;
            if header_bytes > 64 * 1024 {
                return ferr(FetchErrorKind::Network, "response headers too large");
            }
            Ok(line.trim_end_matches(['\r', '\n']).to_string())
        };
        let status_line = read_line(&mut reader)?;
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .filter(|_| status_line.starts_with("HTTP/"))
            .ok_or_else(|| FetchError {
                kind: FetchErrorKind::Network,
                message: "malformed HTTP response".to_string(),
            })?;
        let mut headers: Vec<(String, String)> = Vec::new();
        loop {
            let line = read_line(&mut reader)?;
            if line.is_empty() {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.push((
                    name.trim().to_ascii_lowercase(),
                    value.trim().to_string(),
                ));
            }
        }
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        break (status, headers);
    };

    let no_body = req.method.eq_ignore_ascii_case("HEAD")
        || status == 204
        || status == 304
        || (100..200).contains(&status)
        || (body_mode == BodyMode::SuccessOnly && !(200..300).contains(&status));
    let body = if no_body {
        Vec::new()
    } else {
        read_body(&mut reader, &headers, deadline, max_body, &io_err)?
    };
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn read_body(
    reader: &mut BufReader<Box<dyn ReadWrite>>,
    headers: &[(String, String)],
    deadline: Instant,
    max_body: Option<usize>,
    io_err: &dyn Fn(std::io::Error) -> FetchError,
) -> Result<Vec<u8>, FetchError> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    };
    let mut body: Vec<u8> = Vec::new();
    let push_capped = |body: &mut Vec<u8>, chunk: &[u8]| -> Result<(), FetchError> {
        if let Some(cap) = max_body {
            if body.len() + chunk.len() > cap {
                return ferr(FetchErrorKind::TooLarge, "response body too large");
            }
        }
        body.extend_from_slice(chunk);
        Ok(())
    };
    let chunked = header("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        loop {
            if Instant::now() >= deadline {
                return ferr(FetchErrorKind::Timeout, "The operation timed out.");
            }
            let mut line = String::new();
            reader.read_line(&mut line).map_err(io_err)?;
            let size_str = line.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_str, 16).map_err(|_| FetchError {
                kind: FetchErrorKind::Network,
                message: "malformed chunked body".to_string(),
            })?;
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
                    return ferr(FetchErrorKind::Network, "connection closed mid-body");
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
    if let Some(len) = header("content-length").and_then(|v| v.trim().parse::<usize>().ok()) {
        let mut remaining = len;
        let mut buf = [0u8; 8192];
        while remaining > 0 {
            if Instant::now() >= deadline {
                return ferr(FetchErrorKind::Timeout, "The operation timed out.");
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
            return ferr(FetchErrorKind::Timeout, "The operation timed out.");
        }
        let n = reader.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            break;
        }
        push_capped(&mut body, &buf[..n])?;
    }
    Ok(body)
}

/// `fetch(url, init)` with redirect following. `timeout_ms` bounds the
/// whole exchange including redirects (the TS only bounds Matrix /sync,
/// via AbortController; other callers pass a generous cap so a silent
/// server cannot pin a thread — see matrix.rs / google.rs).
pub fn fetch(url: &str, req: &Request, timeout_ms: u64) -> Result<Response, FetchError> {
    let first = parse_url(url).ok_or_else(|| FetchError {
        kind: FetchErrorKind::InvalidUrl,
        message: "Invalid URL".to_string(),
    })?;
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut current = first;
    let mut req = req.clone();
    for hop in 0..=20 {
        let res = fetch_once(&current, &req, deadline, Some(MAX_BODY_BYTES), BodyMode::Always)?;
        let location = match res.status {
            301 | 302 | 303 | 307 | 308 => res.header("location"),
            _ => None,
        };
        let Some(location) = location else {
            return Ok(res);
        };
        if hop == 20 {
            return ferr(FetchErrorKind::TooManyRedirects, "too many redirects");
        }
        let next = resolve_url(&current, &location).ok_or_else(|| FetchError {
            kind: FetchErrorKind::InvalidUrl,
            message: "Invalid URL".to_string(),
        })?;
        // Fetch-spec method rewriting.
        let rewrite_to_get = match res.status {
            303 => !req.method.eq_ignore_ascii_case("HEAD"),
            301 | 302 => req.method.eq_ignore_ascii_case("POST"),
            _ => false,
        };
        if rewrite_to_get {
            req.method = "GET".to_string();
            req.body = None;
            req.headers.retain(|(n, _)| {
                !n.eq_ignore_ascii_case("content-type")
                    && !n.eq_ignore_ascii_case("content-length")
            });
        }
        if next.origin() != current.origin() {
            req.headers
                .retain(|(n, _)| !n.eq_ignore_ascii_case("authorization"));
        }
        current = next;
    }
    unreachable!("redirect loop returns by hop 20")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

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

    #[test]
    fn js_encoders() {
        assert_eq!(encode_uri_component("!room:matrix.org"), "!room%3Amatrix.org");
        assert_eq!(encode_uri_component("a b/c?d&e=f"), "a%20b%2Fc%3Fd%26e%3Df");
        assert_eq!(encode_uri_component("-_.!~*'()"), "-_.!~*'()");
        assert_eq!(encode_uri_component("é"), "%C3%A9");
        assert_eq!(
            url_search_params(&[("timeout", "25000"), ("since", "s 1+2/~")]),
            "timeout=25000&since=s+1%2B2%2F%7E"
        );
        assert_eq!(
            url_search_params(&[("scope", "https://www.googleapis.com/auth/contacts.readonly")]),
            "scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcontacts.readonly"
        );
    }

    #[test]
    fn js_coercions() {
        use serde_json::json;
        assert!(!js_truthy(None));
        assert!(!js_truthy(Some(&json!(0))));
        assert!(!js_truthy(Some(&json!(""))));
        assert!(js_truthy(Some(&json!([]))));
        assert!(js_truthy(Some(&json!("0"))));
        assert_eq!(js_string_or_empty(Some(&json!(0))), "");
        assert_eq!(js_string_or_empty(Some(&json!(42))), "42");
        assert_eq!(js_string(&json!([1, null, "x"])), "1,,x");
        assert_eq!(js_string(&json!({"a": 1})), "[object Object]");
        assert_eq!(js_number(&json!(" 12 ")), 12.0);
        assert_eq!(js_number(&json!("0x10")), 16.0);
        assert!(js_number(&json!("abc")).is_nan());
        assert_eq!(js_number(&json!(true)), 1.0);
        assert_eq!(js_number_to_string(25000.0), "25000");
        assert_eq!(js_number_to_string(1.5), "1.5");
    }

    /// Stub server recording requests; routes by path.
    fn stub_server() -> (u16, Arc<Mutex<Vec<String>>>) {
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
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_string();
                    seen.lock().unwrap().push(request);
                    let response = match path.as_str() {
                        "/redir-post" => "HTTP/1.1 302 Found\r\nLocation: /target\r\nContent-Length: 0\r\n\r\n".to_string(),
                        "/redir-keep" => "HTTP/1.1 307 Temporary Redirect\r\nLocation: /target\r\nContent-Length: 0\r\n\r\n".to_string(),
                        "/redir-loop" => "HTTP/1.1 302 Found\r\nLocation: /redir-loop\r\nContent-Length: 0\r\n\r\n".to_string(),
                        "/slow" => {
                            std::thread::sleep(Duration::from_millis(2000));
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_string()
                        }
                        _ => "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"ok\":true}".to_string(),
                    };
                    let _ = stream.write_all(response.as_bytes());
                });
            }
        });
        (port, seen)
    }

    #[test]
    fn fetch_redirects_and_timeout() {
        let (port, seen) = stub_server();
        // 302 rewrites POST to GET and drops the body + content headers.
        let req = Request {
            method: "POST".to_string(),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Authorization".to_string(), "Bearer t".to_string()),
            ],
            body: Some(b"{}".to_vec()),
        };
        let res = fetch(&format!("http://127.0.0.1:{port}/redir-post"), &req, 5000).unwrap();
        assert_eq!(res.status, 200);
        assert_eq!(res.json().unwrap()["ok"], true);
        {
            let seen = seen.lock().unwrap();
            assert!(seen[0].starts_with("POST /redir-post"), "{}", seen[0]);
            assert!(seen[1].starts_with("GET /target"), "{}", seen[1]);
            assert!(!seen[1].to_lowercase().contains("content-type"), "{}", seen[1]);
            // Same origin: Authorization survives.
            assert!(seen[1].contains("Authorization: Bearer t"), "{}", seen[1]);
        }
        // 307 preserves method and body.
        let res = fetch(&format!("http://127.0.0.1:{port}/redir-keep"), &req, 5000).unwrap();
        assert_eq!(res.status, 200);
        {
            let seen = seen.lock().unwrap();
            let last = seen.last().unwrap();
            assert!(last.starts_with("POST /target"), "{last}");
            assert!(last.ends_with("{}"), "{last}");
        }
        // Redirect loop errors after 20 hops.
        let err = fetch(&format!("http://127.0.0.1:{port}/redir-loop"), &Request::get(), 5000)
            .unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::TooManyRedirects);
        // Timeout is its own kind (Matrix /sync abort parity).
        let err = fetch(&format!("http://127.0.0.1:{port}/slow"), &Request::get(), 300).unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::Timeout);
        // Invalid / unsupported URLs.
        let err = fetch("not a url", &Request::get(), 1000).unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::InvalidUrl);
        let err = fetch("ftp://example.com/x", &Request::get(), 1000).unwrap_err();
        assert_eq!(err.kind, FetchErrorKind::UnsupportedScheme);
    }
}

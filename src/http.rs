//! Hand-rolled HTTP/1.1 server core (std TcpListener, thread per
//! connection) — no web framework, matching the Bun app's zero-dependency
//! stance. Only what Relay needs: request-line/header parsing,
//! Content-Length and chunked bodies, `Expect: 100-continue`, keep-alive.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{SystemTime, UNIX_EPOCH};

/// Bun.serve's default `maxRequestBodySize` is 128 MiB; keep the same cap
/// (10 attachments × 25 MB is the API-level limit on top of this).
pub const MAX_BODY_BYTES: usize = 128 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;

#[derive(Debug)]
pub struct Request {
    pub method: String,
    /// URL pathname, dot-segment normalized the way `new URL()` does it,
    /// percent-encoding left intact (route matching in server.ts runs on
    /// the encoded pathname).
    pub path: String,
    /// Raw query string without the `?` ("" when absent).
    pub query: String,
    pub version: (u8, u8),
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// `url.searchParams.get(name)` — first value, `+` is space,
    /// percent-decoded, invalid UTF-8 replaced.
    pub fn query_param(&self, name: &str) -> Option<String> {
        for pair in self.query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            if percent_decode_plus(k) == name {
                return Some(percent_decode_plus(v));
            }
        }
        None
    }

    fn wants_close(&self) -> bool {
        let conn = self.header("connection").unwrap_or("");
        let has = |tok: &str| conn.split(',').any(|t| t.trim().eq_ignore_ascii_case(tok));
        if has("close") {
            return true;
        }
        // HTTP/1.0 closes unless it asks for keep-alive; 1.1 keeps alive.
        self.version < (1, 1) && !has("keep-alive")
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, content_type: &str, body: Vec<u8>) -> Response {
        Response {
            status,
            headers: vec![("Content-Type".to_string(), content_type.to_string())],
            body,
        }
    }

    /// `json(v, status)` in server.ts: JSON body, `application/json`.
    pub fn json<T: serde::Serialize>(status: u16, value: &T) -> Response {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Response::new(status, "application/json", body)
    }

    pub fn error(status: u16, message: &str) -> Response {
        #[derive(serde::Serialize)]
        struct Err<'a> {
            error: &'a str,
        }
        Response::json(status, &Err { error: message })
    }

    pub fn header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        _ => "Status",
    }
}

/// IMF-fixdate for the `Date` header, from a Unix timestamp (seconds).
pub fn http_date(unix_secs: i64) -> String {
    const DAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let days = unix_secs.div_euclid(86400);
    let secs = unix_secs.rem_euclid(86400);
    let weekday = DAYS[days.rem_euclid(7) as usize]; // 1970-01-01 was Thursday
                                                     // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!(
        "{}, {:02} {} {:04} {:02}:{:02}:{:02} GMT",
        weekday,
        d,
        MONTHS[(m - 1) as usize],
        year,
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

fn now_http_date() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    http_date(secs)
}

/// Percent-decode (`decodeURIComponent` for route params). `+` stays `+`;
/// invalid sequences stay literal. Result is lossy UTF-8.
pub fn percent_decode(s: &str) -> String {
    percent_decode_impl(s, false)
}

fn percent_decode_plus(s: &str) -> String {
    percent_decode_impl(s, true)
}

fn percent_decode_impl(s: &str, plus_as_space: bool) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi * 16 + lo);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Split a request target into (pathname, query) with `new URL()`
/// normalization: absolute-form targets lose scheme+authority, backslashes
/// count as slashes, `.`/`..` segments (including `%2e` spellings) resolve,
/// fragments drop. Percent-encoding elsewhere is preserved.
pub fn split_target(target: &str) -> (String, String) {
    let mut rest = target;
    if let Some(idx) = rest.find("://") {
        let after = &rest[idx + 3..];
        rest = match after.find('/') {
            Some(i) => &after[i..],
            None => "/",
        };
    }
    if rest == "*" {
        rest = "/";
    }
    let rest = rest.split('#').next().unwrap_or("/");
    let (raw_path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, q.to_string()),
        None => (rest, String::new()),
    };
    let raw_path = raw_path.replace('\\', "/");
    let is_dot = |seg: &str, dots: usize| {
        // ".", "..", "%2e", ".%2e", "%2e.", "%2e%2e" (any case)
        let lower = seg.to_ascii_lowercase();
        let normalized = lower.replace("%2e", ".");
        normalized == ".".repeat(dots)
    };
    let mut segments: Vec<&str> = Vec::new();
    let mut trailing_slash = false;
    for seg in raw_path.split('/') {
        if seg.is_empty() {
            trailing_slash = true;
            continue;
        }
        trailing_slash = false;
        if is_dot(seg, 1) {
            trailing_slash = true;
        } else if is_dot(seg, 2) {
            segments.pop();
            trailing_slash = true;
        } else {
            segments.push(seg);
        }
    }
    let mut path = String::from("/");
    path.push_str(&segments.join("/"));
    if trailing_slash && !segments.is_empty() && !path.ends_with('/') {
        path.push('/');
    }
    (path, query)
}

pub enum ReadOutcome {
    Request(Request),
    /// Clean EOF between requests (keep-alive idle close).
    Eof,
    /// Malformed/oversized request: respond with this, then close.
    Reject(Response),
}

fn read_line(reader: &mut impl BufRead) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        match chunk.iter().position(|&b| b == b'\n') {
            Some(i) => {
                buf.extend_from_slice(&chunk[..=i]);
                reader.consume(i + 1);
                break;
            }
            None => {
                buf.extend_from_slice(chunk);
                let n = chunk.len();
                reader.consume(n);
                if buf.len() > MAX_LINE_BYTES {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                }
            }
        }
    }
    if buf.len() > MAX_LINE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
    }
    let mut line = String::from_utf8_lossy(&buf).into_owned();
    while line.ends_with('\n') || line.ends_with('\r') {
        line.pop();
    }
    Ok(Some(line))
}

fn read_exact_capped(reader: &mut impl Read, n: usize) -> io::Result<Vec<u8>> {
    let mut body = Vec::with_capacity(n.min(1 << 20));
    let mut limited = reader.take(n as u64);
    limited.read_to_end(&mut body)?;
    if body.len() != n {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short body"));
    }
    Ok(body)
}

pub fn read_request(reader: &mut BufReader<TcpStream>, writer: &mut TcpStream) -> ReadOutcome {
    let bad = |msg: &str| ReadOutcome::Reject(Response::error(400, msg));
    // Skip stray blank lines before the request line (RFC 9112 §2.2).
    let mut request_line = loop {
        match read_line(reader) {
            Ok(Some(line)) if line.is_empty() => continue,
            Ok(Some(line)) => break line,
            Ok(None) => return ReadOutcome::Eof,
            Err(_) => return bad("bad request"),
        }
    };
    let parts: Vec<&str> = request_line.split(' ').collect();
    if parts.len() != 3 || parts[0].is_empty() || !parts[2].starts_with("HTTP/") {
        return bad("bad request");
    }
    let method = parts[0].to_string();
    let target = parts[1].to_string();
    let version = match parts[2] {
        "HTTP/1.0" => (1, 0),
        "HTTP/1.1" => (1, 1),
        _ => return bad("bad request"),
    };
    request_line.clear();

    let mut headers: Vec<(String, String)> = Vec::new();
    loop {
        match read_line(reader) {
            Ok(Some(line)) if line.is_empty() => break,
            Ok(Some(line)) => {
                if headers.len() >= MAX_HEADERS {
                    return bad("bad request");
                }
                match line.split_once(':') {
                    Some((k, v)) if !k.trim().is_empty() => {
                        headers.push((k.trim().to_string(), v.trim().to_string()));
                    }
                    _ => return bad("bad request"),
                }
            }
            _ => return bad("bad request"),
        }
    }

    let header = |name: &str| -> Option<&str> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    };

    if let Some(expect) = header("expect") {
        if expect.eq_ignore_ascii_case("100-continue") {
            let _ = writer.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
            let _ = writer.flush();
        }
    }

    let chunked = header("transfer-encoding")
        .map(|v| {
            v.split(',')
                .any(|t| t.trim().eq_ignore_ascii_case("chunked"))
        })
        .unwrap_or(false);

    let body = if chunked {
        let mut body = Vec::new();
        loop {
            let size_line = match read_line(reader) {
                Ok(Some(l)) => l,
                _ => return bad("bad request"),
            };
            let size_str = size_line.split(';').next().unwrap_or("").trim();
            let size = match usize::from_str_radix(size_str, 16) {
                Ok(s) => s,
                Err(_) => return bad("bad request"),
            };
            if size == 0 {
                // Trailer headers until a blank line.
                loop {
                    match read_line(reader) {
                        Ok(Some(l)) if l.is_empty() => break,
                        Ok(Some(_)) => continue,
                        _ => return bad("bad request"),
                    }
                }
                break;
            }
            if body.len() + size > MAX_BODY_BYTES {
                return ReadOutcome::Reject(Response::error(413, "request body too large"));
            }
            match read_exact_capped(reader, size) {
                Ok(chunk) => body.extend_from_slice(&chunk),
                Err(_) => return bad("bad request"),
            }
            // Chunk-terminating CRLF.
            match read_line(reader) {
                Ok(Some(l)) if l.is_empty() => {}
                _ => return bad("bad request"),
            }
        }
        body
    } else if let Some(cl) = header("content-length") {
        let lengths: Vec<&str> = headers
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .map(|(_, v)| v.as_str())
            .collect();
        if lengths.iter().any(|v| *v != cl) {
            return bad("bad request");
        }
        let n: usize = match cl.trim().parse() {
            Ok(n) => n,
            Err(_) => return bad("bad request"),
        };
        if n > MAX_BODY_BYTES {
            return ReadOutcome::Reject(Response::error(413, "request body too large"));
        }
        match read_exact_capped(reader, n) {
            Ok(b) => b,
            Err(_) => return bad("bad request"),
        }
    } else {
        Vec::new()
    };

    let (path, query) = split_target(&target);
    ReadOutcome::Request(Request {
        method,
        path,
        query,
        version,
        headers,
        body,
    })
}

pub fn write_response(
    writer: &mut TcpStream,
    req: Option<&Request>,
    resp: &Response,
    close: bool,
) -> io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    head.push_str(&format!("Date: {}\r\n", now_http_date()));
    for (k, v) in &resp.headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    if close {
        head.push_str("Connection: close\r\n");
    } else if let Some(r) = req {
        if r.version < (1, 1) {
            head.push_str("Connection: keep-alive\r\n");
        }
    }
    head.push_str("\r\n");
    writer.write_all(head.as_bytes())?;
    // HEAD answers carry the GET headers but no body.
    let is_head = req.map(|r| r.method == "HEAD").unwrap_or(false);
    if !is_head && !resp.body.is_empty() {
        writer.write_all(&resp.body)?;
    }
    writer.flush()
}

/// Serve one connection: loop over keep-alive requests, dispatching each
/// to `handler`. Returns when the peer closes or asks to close.
pub fn handle_connection<F>(stream: TcpStream, handler: F)
where
    F: Fn(&Request) -> Response,
{
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(60)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_secs(60)));
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::with_capacity(16 * 1024, stream);
    loop {
        match read_request(&mut reader, &mut writer) {
            ReadOutcome::Eof => return,
            ReadOutcome::Reject(resp) => {
                let _ = write_response(&mut writer, None, &resp, true);
                return;
            }
            ReadOutcome::Request(req) => {
                let close = req.wants_close();
                let resp = handler(&req);
                if write_response(&mut writer, Some(&req), &resp, close).is_err() || close {
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_date_known_epochs() {
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1609459200), "Fri, 01 Jan 2021 00:00:00 GMT");
        assert_eq!(http_date(1700000000), "Tue, 14 Nov 2023 22:13:20 GMT");
    }

    #[test]
    fn target_normalization() {
        assert_eq!(split_target("/"), ("/".into(), "".into()));
        assert_eq!(
            split_target("/app.js?v=2"),
            ("/app.js".into(), "v=2".into())
        );
        assert_eq!(split_target("/../data/config.json").0, "/data/config.json");
        assert_eq!(split_target("/a/./b/../c").0, "/a/c");
        assert_eq!(split_target("/%2e%2e/data").0, "/data");
        assert_eq!(split_target("/a//b").0, "/a/b");
        assert_eq!(
            split_target("http://localhost:3006/api/status").0,
            "/api/status"
        );
        // Percent-encoding survives (encoded pathname, like new URL()).
        assert_eq!(split_target("/%61pp.js").0, "/%61pp.js");
        assert_eq!(split_target("/conversations/").0, "/conversations/");
    }

    #[test]
    fn percent_decoding() {
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("a+b"), "a+b");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("%E2%9C%93"), "✓");
    }

    #[test]
    fn query_params() {
        let req = Request {
            method: "GET".into(),
            path: "/x".into(),
            query: "since=123&q=hello+world&q=second&flag".into(),
            version: (1, 1),
            headers: vec![],
            body: vec![],
        };
        assert_eq!(req.query_param("since").as_deref(), Some("123"));
        assert_eq!(req.query_param("q").as_deref(), Some("hello world"));
        assert_eq!(req.query_param("flag").as_deref(), Some(""));
        assert_eq!(req.query_param("missing"), None);
    }
}

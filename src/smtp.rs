//! SMTP client for Relay: plain, STARTTLS, or implicit TLS. Port of
//! `src/smtp.ts`. Used for email sends and for SMS-via-Google-Voice (email
//! to the GV gateway).
//!
//! Two deliberate deviations from the TS, both in broken/unsafe corners:
//! - STARTTLS: the TS closes the plaintext connection and reconnects with
//!   implicit TLS expecting a fresh greeting, which cannot work against a
//!   real STARTTLS (587) server (the settings UI labels the option
//!   "STARTTLS (587)"). Here the same socket is upgraded via rustls, then
//!   EHLO is re-issued, as the TS flow also does.
//! - AUTH failure messages: the TS `cmd` error embeds the first word of the
//!   raw line, which for the credential lines is the base64 user/password.
//!   Those two commands report as `SMTP AUTH failed: …` instead — secrets
//!   never leave in errors or logs.
//!
//! The TS connect timeout is 30s and reads wait forever after that; here
//! reads/writes also cap at 30s so a silent server cannot pin a thread.

use crate::config::Settings;
use crate::db::now_millis;
use crate::fetch::{js_number, js_string_or_empty};
use crate::tz::{civil_from_millis_utc, weekday_from_days, DAY_MS};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct SmtpError {
    pub status: i64,
    pub message: String,
}

impl std::fmt::Display for SmtpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for SmtpError {}

fn serr<T>(status: i64, message: impl Into<String>) -> Result<T, SmtpError> {
    Err(SmtpError {
        status,
        message: message.into(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct SmtpConfig {
    pub host: String,
    /// 0 = default (465, or 587 for the STARTTLS reconnect in TS).
    pub port: u16,
    /// "ssl" | "starttls" | "none"
    pub secure: String,
    pub user: String,
    pub pass: String,
    /// Envelope + From: address, e.g. you@gmail.com.
    pub from: String,
    pub from_name: Option<String>,
}

impl SmtpConfig {
    /// `settings.smtp` as the TS passes it to sendMail/validateSmtp.
    /// String fields take the `String(x || "")` shape; the port goes
    /// through `Number()` (the settings UI may store it as a string),
    /// with 0/NaN meaning "default" downstream (`cfg.port || 465`).
    pub fn from_settings(s: &Settings) -> SmtpConfig {
        let field = |name: &str| js_string_or_empty(s.get("smtp", name));
        let port = s.get("smtp", "port").map(js_number).unwrap_or(0.0);
        let from_name = field("fromName");
        SmtpConfig {
            host: field("host"),
            port: if port.is_finite() && port > 0.0 {
                port.min(65535.0) as u16
            } else {
                0
            },
            secure: field("secure"),
            user: field("user"),
            pass: field("pass"),
            from: field("from"),
            from_name: if from_name.is_empty() {
                None
            } else {
                Some(from_name)
            },
        }
    }
}

const TIMEOUT_MS: u64 = 30_000;

fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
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

fn b64(s: &str) -> String {
    base64(s.as_bytes())
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            #[allow(deprecated)]
            let config = rustls::ClientConfig::builder()
                .with_root_certificates(roots)
                .with_no_client_auth();
            Arc::new(config)
        })
        .clone()
}

enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

struct SmtpConn {
    stream: Option<Stream>,
    buf: Vec<u8>,
}

impl SmtpConn {
    fn new() -> SmtpConn {
        SmtpConn {
            stream: None,
            buf: Vec::new(),
        }
    }

    fn open(&mut self, host: &str, port: u16, tls: bool) -> Result<(), SmtpError> {
        let deadline = Instant::now() + Duration::from_millis(TIMEOUT_MS);
        let unreachable = |msg: String| SmtpError {
            status: 0,
            message: format!("mail server not reachable ({host}:{port}) \u{2014} {msg}"),
        };
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|e| unreachable(e.to_string()))?
            .collect();
        if addrs.is_empty() {
            return Err(unreachable("connection failed".to_string()));
        }
        let mut last_err: Option<std::io::Error> = None;
        let mut tcp: Option<TcpStream> = None;
        for addr in &addrs {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(unreachable("timed out".to_string()));
            }
            match TcpStream::connect_timeout(addr, remaining) {
                Ok(s) => {
                    tcp = Some(s);
                    break;
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::TimedOut || Instant::now() >= deadline {
                        return Err(unreachable("timed out".to_string()));
                    }
                    last_err = Some(e);
                }
            }
        }
        let tcp = match tcp {
            Some(s) => s,
            None => {
                return Err(unreachable(
                    last_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "connection failed".to_string()),
                ))
            }
        };
        let timeout = Duration::from_millis(TIMEOUT_MS);
        tcp.set_read_timeout(Some(timeout)).ok();
        tcp.set_write_timeout(Some(timeout)).ok();
        tcp.set_nodelay(true).ok();
        self.buf.clear();
        if tls {
            self.stream = Some(Stream::Tls(Box::new(
                tls_wrap(tcp, host).map_err(unreachable)?,
            )));
        } else {
            self.stream = Some(Stream::Plain(tcp));
        }
        Ok(())
    }

    /// Read one CRLF-terminated line (TS splits only on \r\n).
    fn read_line(&mut self) -> Result<String, SmtpError> {
        loop {
            if let Some(i) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line: Vec<u8> = self.buf.drain(..i + 2).collect();
                return Ok(String::from_utf8_lossy(&line[..line.len() - 2]).into_owned());
            }
            let mut chunk = [0u8; 4096];
            let stream = self.stream.as_mut().expect("open before read");
            match stream.read(&mut chunk) {
                Ok(0) => return serr(0, "connection closed by server"),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => return serr(0, "connection closed by server"),
            }
        }
    }

    fn read_reply(&mut self) -> Result<(i64, String), SmtpError> {
        let mut lines: Vec<String> = Vec::new();
        loop {
            let line = self.read_line()?;
            lines.push(line.clone());
            let b = line.as_bytes();
            let matched = b.len() >= 4
                && b[..3].iter().all(|c| c.is_ascii_digit())
                && (b[3] == b' ' || b[3] == b'-');
            if matched && b[3] == b' ' {
                let code: i64 = line[..3].parse().unwrap_or(0);
                return Ok((code, lines.join("\n")));
            }
            if !matched {
                return serr(0, format!("unexpected SMTP reply: {line}"));
            }
        }
    }

    fn write_raw(&mut self, raw: &str) -> Result<(), SmtpError> {
        let stream = self.stream.as_mut().expect("open before write");
        stream
            .write_all(raw.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| SmtpError {
                status: 0,
                message: e.to_string(),
            })
    }

    /// `cmd(expect, raw)`; `label` is what error messages call the command
    /// (the TS uses the raw line's first word — except credentials, above).
    fn cmd(&mut self, expect: &[i64], raw: &str, label: &str) -> Result<String, SmtpError> {
        self.write_raw(&format!("{raw}\r\n"))?;
        let (code, text) = self.read_reply()?;
        if !expect.contains(&code) {
            return serr(
                code,
                format!(
                    "SMTP {label} failed: {}",
                    text.split('\n').next().unwrap_or("")
                ),
            );
        }
        Ok(text)
    }

    fn cmd_word(&mut self, expect: &[i64], raw: &str) -> Result<String, SmtpError> {
        let label = raw.split(' ').next().unwrap_or("").to_string();
        self.cmd(expect, raw, &label)
    }

    /// Upgrade the live plaintext socket to TLS (see module note), then
    /// EHLO again. Any buffered plaintext bytes are discarded, as the TS
    /// discards its buffer on reconnect.
    fn start_tls(&mut self, host: &str) -> Result<(), SmtpError> {
        let plain = match self.stream.take() {
            Some(Stream::Plain(tcp)) => tcp,
            other => {
                self.stream = other;
                return serr(0, "connection closed by server");
            }
        };
        self.buf.clear();
        let wrapped = tls_wrap(plain, host).map_err(|msg| SmtpError {
            status: 0,
            message: msg,
        })?;
        self.stream = Some(Stream::Tls(Box::new(wrapped)));
        self.cmd_word(&[250], "EHLO relay")?;
        Ok(())
    }

    fn close(&mut self) {
        self.stream = None;
    }
}

fn tls_wrap(
    tcp: TcpStream,
    host: &str,
) -> Result<rustls::StreamOwned<rustls::ClientConnection, TcpStream>, String> {
    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
        .map_err(|_| "connection failed".to_string())?;
    let conn = rustls::ClientConnection::new(tls_config(), server_name)
        .map_err(|_| "connection failed".to_string())?;
    let mut stream = rustls::StreamOwned::new(conn, tcp);
    // Force the handshake now so TLS failures surface at connect time,
    // like Bun's connect({tls}).
    while stream.conn.is_handshaking() {
        stream
            .conn
            .complete_io(&mut stream.sock)
            .map_err(|e| e.to_string())?;
    }
    Ok(stream)
}

#[derive(Clone, Debug)]
pub struct MailAttachment {
    pub filename: String,
    pub mime: String,
    /// Raw file bytes.
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct SendMailOpts {
    pub to: Vec<String>,
    pub subject: String,
    pub text: String,
    /// Message-ID to thread under (In-Reply-To + References). Used for SMS:
    /// Google Voice only delivers mail sent as a reply to its last forward.
    pub in_reply_to: Option<String>,
    /// Outbound Message-ID for this send. Generated by the caller (see
    /// new_message_id) so it can be stored and later matched against the
    /// copy that lands in the Sent folder.
    pub message_id: Option<String>,
    /// Files to attach. Only honored on the email channel.
    pub attachments: Vec<MailAttachment>,
}

fn base36(mut n: u64) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".to_string();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize] as char);
        n /= 36;
    }
    out.iter().rev().collect()
}

pub(crate) fn rand_base36(len: usize) -> String {
    const DIGITS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut bytes = vec![0u8; len];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_ok();
    if !filled {
        let mut x = now_millis() as u64 ^ ((std::process::id() as u64) << 32);
        for b in bytes.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    bytes
        .iter()
        .map(|b| DIGITS[(*b % 36) as usize] as char)
        .collect()
}

/// A fresh, unique Message-ID for an outbound send.
pub fn new_message_id() -> String {
    format!(
        "<{}.{}@relay>",
        base36(now_millis().max(0) as u64),
        rand_base36(10)
    )
}

fn dot_stuff(text: &str) -> String {
    text.split('\n')
        .map(|l| {
            if let Some(rest) = l.strip_prefix('.') {
                format!("..{rest}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\r\n")
}

/// Strip anything that could break a MIME header line.
fn clean_filename(name: &str) -> String {
    let base = if name.is_empty() { "file" } else { name };
    let cleaned: String = base
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '"'))
        .collect();
    let sliced: String = cleaned.chars().take(120).collect();
    if sliced.is_empty() {
        "file".to_string()
    } else {
        sliced
    }
}

fn b64_chunked(data: &[u8]) -> String {
    // base64.replace(/.{76}/g, "$&\r\n") — CRLF after every full 76 chars,
    // including a trailing one when the length is an exact multiple.
    let encoded = base64(data);
    let mut out = String::new();
    let bytes = encoded.as_bytes();
    let mut i = 0;
    while i + 76 <= bytes.len() {
        out.push_str(&encoded[i..i + 76]);
        out.push_str("\r\n");
        i += 76;
    }
    out.push_str(&encoded[i..]);
    out
}

/// `new Date(ms).toUTCString()` — "Wed, 23 Dec 2026 14:14:24 GMT".
fn utc_string(ms: i64) -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let (y, mo, d, h, mi, s, _) = civil_from_millis_utc(ms);
    let wd = weekday_from_days(ms.div_euclid(DAY_MS));
    format!(
        "{}, {:02} {} {} {:02}:{:02}:{:02} GMT",
        DAYS[wd as usize],
        d,
        MONTHS[(mo - 1) as usize],
        y,
        h,
        mi,
        s
    )
}

fn build_message_at(cfg: &SmtpConfig, opts: &SendMailOpts, now_ms: i64, boundary: &str) -> String {
    let from_name = match cfg.from_name.as_deref().filter(|n| !n.is_empty()) {
        Some(n) => format!("\"{}\" ", n.replace('"', "")),
        None => String::new(),
    };
    let subject: String = opts
        .subject
        .chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect();
    let mut headers = vec![
        format!("From: {from_name}<{}>", cfg.from),
        format!("To: {}", opts.to.join(", ")),
        format!("Subject: {subject}"),
        format!("Date: {}", utc_string(now_ms)),
        "MIME-Version: 1.0".to_string(),
        "X-Mailer: Relay".to_string(),
    ];
    if let Some(mid) = opts.message_id.as_deref().filter(|m| !m.is_empty()) {
        let clean: String = mid
            .chars()
            .filter(|c| !matches!(c, '<' | '>' | '\r' | '\n') && !is_js_space(*c))
            .take(120)
            .collect();
        if !clean.is_empty() {
            headers.push(format!("Message-ID: <{clean}>"));
        }
    }
    if let Some(reply) = opts.in_reply_to.as_deref().filter(|r| !r.is_empty()) {
        headers.push(format!("In-Reply-To: {reply}"));
        headers.push(format!("References: {reply}"));
    }
    let attachments: Vec<&MailAttachment> = opts
        .attachments
        .iter()
        .filter(|a| !a.data.is_empty())
        .collect();
    // text.replace(/\r?\n/g, "\n") — a lone \r survives.
    let body_text = {
        let mut normalized = String::new();
        let mut chars = opts.text.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
                normalized.push('\n');
            } else {
                normalized.push(c);
            }
        }
        dot_stuff(&normalized)
    };
    if attachments.is_empty() {
        headers.push("Content-Type: text/plain; charset=\"utf-8\"".to_string());
        headers.push("Content-Transfer-Encoding: 8bit".to_string());
        return headers.join("\r\n") + "\r\n\r\n" + &body_text;
    }
    headers.push(format!(
        "Content-Type: multipart/mixed; boundary=\"{boundary}\""
    ));
    let mut parts = vec![format!(
        "--{boundary}\r\nContent-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: 8bit\r\n\r\n{body_text}"
    )];
    for a in attachments {
        let filename = clean_filename(&a.filename);
        let mime_base = if a.mime.is_empty() {
            "application/octet-stream"
        } else {
            &a.mime
        };
        let mime: String = mime_base
            .chars()
            .filter(|c| !matches!(c, '\r' | '\n' | ';'))
            .collect();
        parts.push(format!(
            "--{boundary}\r\nContent-Type: {mime}; name=\"{filename}\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"{filename}\"\r\n\r\n{}",
            b64_chunked(&a.data)
        ));
    }
    headers.join("\r\n") + "\r\n\r\n" + &parts.join("\r\n") + &format!("\r\n--{boundary}--\r\n")
}

fn is_js_space(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{000b}' | '\u{000c}' | '\r' | ' ' | '\u{00a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

pub fn build_message(cfg: &SmtpConfig, opts: &SendMailOpts) -> String {
    let now = now_millis();
    let boundary = format!("relay-{}-{}", base36(now.max(0) as u64), rand_base36(8));
    build_message_at(cfg, opts, now, &boundary)
}

fn effective_port(cfg: &SmtpConfig) -> u16 {
    if cfg.port == 0 {
        465
    } else {
        cfg.port
    }
}

/// Connect, greet, EHLO, STARTTLS if configured, AUTH LOGIN if a user is
/// set. Shared by send_mail and validate_smtp (the TS duplicates it).
fn connect_and_auth(cfg: &SmtpConfig, greeting_detail: bool) -> Result<SmtpConn, SmtpError> {
    let mut conn = SmtpConn::new();
    conn.open(&cfg.host, effective_port(cfg), cfg.secure == "ssl")?;
    let result = (|| {
        let (code, text) = conn.read_reply()?;
        if code != 220 {
            return if greeting_detail {
                serr(
                    code,
                    format!(
                        "SMTP greeting failed: {}",
                        text.split('\n').next().unwrap_or("")
                    ),
                )
            } else {
                serr(code, "SMTP greeting failed")
            };
        }
        conn.cmd_word(&[250], "EHLO relay")?;
        if cfg.secure == "starttls" {
            conn.cmd_word(&[220], "STARTTLS")?;
            conn.start_tls(&cfg.host)?;
            conn.cmd_word(&[250], "EHLO relay")?;
        }
        if !cfg.user.is_empty() {
            conn.cmd_word(&[334], "AUTH LOGIN")?;
            conn.cmd(&[334], &b64(&cfg.user), "AUTH")?;
            conn.cmd(&[235], &b64(&cfg.pass), "AUTH")?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(conn),
        Err(e) => {
            conn.close();
            Err(e)
        }
    }
}

pub fn send_mail(cfg: &SmtpConfig, opts: &SendMailOpts) -> Result<(), SmtpError> {
    if cfg.host.is_empty() || cfg.from.is_empty() {
        return serr(400, "SMTP is not configured \u{2014} add it in Settings");
    }
    let mut conn = connect_and_auth(cfg, true)?;
    let result = (|| {
        conn.cmd_word(&[250], &format!("MAIL FROM:<{}>", cfg.from))?;
        for rcpt in &opts.to {
            conn.cmd_word(&[250, 251], &format!("RCPT TO:<{rcpt}>"))?;
        }
        conn.cmd_word(&[354], "DATA")?;
        conn.write_raw(&format!("{}\r\n.\r\n", build_message(cfg, opts)))?;
        let (code, text) = conn.read_reply()?;
        if code != 250 {
            return serr(
                code,
                format!(
                    "message rejected: {}",
                    text.split('\n').next().unwrap_or("")
                ),
            );
        }
        let _ = conn.cmd_word(&[221], "QUIT");
        Ok(())
    })();
    conn.close();
    result
}

/// Google Voice SMS email gateway for a 10-digit NANP number.
pub fn gv_gateway_address(number: &str, mms: bool) -> String {
    let digits: String = number.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = if digits.len() == 11 && digits.starts_with('1') {
        digits[1..].to_string()
    } else {
        digits
    };
    format!(
        "{digits}@{}.voice.google.com",
        if mms { "mms" } else { "txt" }
    )
}

pub fn validate_smtp(cfg: &SmtpConfig) -> Result<(), SmtpError> {
    let mut conn = connect_and_auth(cfg, false)?;
    let _ = conn.cmd_word(&[221], "QUIT");
    conn.close();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    fn cfg(port: u16) -> SmtpConfig {
        SmtpConfig {
            host: "127.0.0.1".into(),
            port,
            secure: "none".into(),
            user: "me@example.com".into(),
            pass: "hunter2".into(),
            from: "me@example.com".into(),
            from_name: None,
        }
    }

    /// Stub SMTP server: script of (expect-prefix, reply) steps; captures
    /// the DATA payload. Replies 250 to anything unscripted after EHLO.
    fn stub_server(script: Vec<(&'static str, &'static str)>) -> (u16, mpsc::Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
            let mut reader = BufReader::new(sock.try_clone().unwrap());
            let mut writer = sock;
            writer.write_all(b"220 stub ESMTP ready\r\n").unwrap();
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
                        writer.write_all(b"250 queued\r\n").unwrap();
                    } else {
                        data.push_str(&line);
                    }
                    continue;
                }
                let upper = line.to_ascii_uppercase();
                let mut replied = false;
                for (prefix, reply) in &script {
                    if upper.starts_with(prefix) || line.starts_with(prefix) {
                        writer.write_all(reply.as_bytes()).unwrap();
                        replied = true;
                        if *prefix == "DATA" && reply.starts_with("354") {
                            in_data = true;
                        }
                        break;
                    }
                }
                if !replied {
                    if upper.starts_with("QUIT") {
                        writer.write_all(b"221 bye\r\n").unwrap();
                        break;
                    } else if upper.starts_with("EHLO") {
                        writer
                            .write_all(b"250-stub greets you\r\n250 AUTH LOGIN\r\n")
                            .unwrap();
                    } else if upper.starts_with("AUTH LOGIN") {
                        writer.write_all(b"334 VXNlcm5hbWU6\r\n").unwrap();
                    } else if upper.starts_with("DATA") {
                        writer.write_all(b"354 go ahead\r\n").unwrap();
                        in_data = true;
                    } else {
                        // AUTH credential lines and MAIL/RCPT land here;
                        // distinguish by expecting 334 then 235 via script
                        // in the tests that care.
                        writer.write_all(b"250 ok\r\n").unwrap();
                    }
                }
            }
            let _ = tx.send(data);
        });
        (port, rx)
    }

    #[test]
    fn build_message_plain() {
        let mut c = cfg(465);
        c.from_name = Some("Me \"Myself\"".into());
        let opts = SendMailOpts {
            to: vec!["a@example.com".into(), "b@example.com".into()],
            subject: "Hi\r\nthere".into(),
            text: "line one\r\n.line two\nlast".into(),
            in_reply_to: Some("<prev@x>".into()),
            message_id: Some("<abc.123@relay>".into()),
            attachments: Vec::new(),
        };
        // 2026-12-23T14:14:24Z is a Wednesday.
        let msg = build_message_at(&c, &opts, 1_798_035_264_000, "relay-test");
        assert_eq!(
            msg,
            "From: \"Me Myself\" <me@example.com>\r\n\
             To: a@example.com, b@example.com\r\n\
             Subject: Hi  there\r\n\
             Date: Wed, 23 Dec 2026 14:14:24 GMT\r\n\
             MIME-Version: 1.0\r\n\
             X-Mailer: Relay\r\n\
             Message-ID: <abc.123@relay>\r\n\
             In-Reply-To: <prev@x>\r\n\
             References: <prev@x>\r\n\
             Content-Type: text/plain; charset=\"utf-8\"\r\n\
             Content-Transfer-Encoding: 8bit\r\n\
             \r\n\
             line one\r\n..line two\r\nlast"
        );
    }

    #[test]
    fn build_message_multipart_and_cleaning() {
        let c = cfg(465);
        let opts = SendMailOpts {
            to: vec!["a@example.com".into()],
            subject: "Files".into(),
            text: "see attached".into(),
            attachments: vec![
                MailAttachment {
                    filename: "re\"port\r\n.pdf".into(),
                    mime: "application/pdf; evil".into(),
                    data: vec![b'x'; 100],
                },
                MailAttachment {
                    filename: "empty.bin".into(),
                    mime: String::new(),
                    data: Vec::new(), // filtered out
                },
            ],
            ..Default::default()
        };
        let msg = build_message_at(&c, &opts, 1_798_035_264_000, "relay-BOUND");
        assert!(msg.contains("Content-Type: multipart/mixed; boundary=\"relay-BOUND\""));
        assert!(msg.contains("Content-Type: application/pdf evil; name=\"report.pdf\""));
        assert!(msg.contains("Content-Disposition: attachment; filename=\"report.pdf\""));
        assert!(!msg.contains("empty.bin"));
        assert!(msg.ends_with("\r\n--relay-BOUND--\r\n"));
        // 100 bytes -> 136 b64 chars -> 76 + CRLF + 60.
        let b64_part = msg.split("\r\n\r\n").last().unwrap();
        let first_line = b64_part.lines().next().unwrap();
        assert_eq!(first_line.len(), 76);
        // Exact-multiple chunking keeps the trailing CRLF (JS replace).
        assert_eq!(b64_chunked(&vec![0u8; 57]).len(), 76 + 2);
        assert_eq!(clean_filename(""), "file");
        assert_eq!(clean_filename("\"\"\r\n"), "file");
    }

    #[test]
    fn message_id_and_gateway_shapes() {
        let mid = new_message_id();
        assert!(mid.starts_with('<') && mid.ends_with("@relay>"), "{mid}");
        assert_eq!(
            gv_gateway_address("(513) 555-1234", false),
            "5135551234@txt.voice.google.com"
        );
        assert_eq!(
            gv_gateway_address("1-513-555-1234", true),
            "5135551234@mms.voice.google.com"
        );
        assert_eq!(
            gv_gateway_address("5551234", false),
            "5551234@txt.voice.google.com"
        );
    }

    #[test]
    fn send_plain_with_auth_and_data_capture() {
        // AUTH LOGIN -> 334, user -> 334, pass -> 235 via script prefixes
        // on the base64 lines.
        let user_b64 = b64("me@example.com");
        let pass_b64 = b64("hunter2");
        let (port, rx) = stub_server(vec![
            // Leak the strings to get 'static prefixes for the script.
            (Box::leak(user_b64.into_boxed_str()), "334 UGFzc3dvcmQ6\r\n"),
            (
                Box::leak(pass_b64.into_boxed_str()),
                "235 authenticated\r\n",
            ),
        ]);
        let opts = SendMailOpts {
            to: vec!["shy@example.com".into()],
            subject: "hello".into(),
            text: "body text".into(),
            message_id: Some(new_message_id()),
            ..Default::default()
        };
        send_mail(&cfg(port), &opts).unwrap();
        let data = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(data.contains("Subject: hello\r\n"), "{data}");
        assert!(data.contains("body text"), "{data}");
        assert!(data.contains("Message-ID: <"), "{data}");
    }

    #[test]
    fn auth_failure_redacts_credentials() {
        let user_b64 = b64("me@example.com");
        let pass_b64 = b64("hunter2");
        let (port, _rx) = stub_server(vec![
            (Box::leak(user_b64.into_boxed_str()), "334 UGFzc3dvcmQ6\r\n"),
            (
                Box::leak(pass_b64.clone().into_boxed_str()),
                "535 authentication failed\r\n",
            ),
        ]);
        let opts = SendMailOpts {
            to: vec!["shy@example.com".into()],
            subject: "hello".into(),
            text: "body".into(),
            ..Default::default()
        };
        let e = send_mail(&cfg(port), &opts).unwrap_err();
        assert_eq!(e.status, 535);
        assert_eq!(e.message, "SMTP AUTH failed: 535 authentication failed");
        assert!(!e.message.contains(&pass_b64));
        assert!(!e.message.contains("hunter2"));
    }

    #[test]
    fn validate_and_not_configured_and_unreachable() {
        let user_b64 = b64("me@example.com");
        let pass_b64 = b64("hunter2");
        let (port, _rx) = stub_server(vec![
            (Box::leak(user_b64.into_boxed_str()), "334 UGFzc3dvcmQ6\r\n"),
            (Box::leak(pass_b64.into_boxed_str()), "235 ok\r\n"),
        ]);
        validate_smtp(&cfg(port)).unwrap();

        let mut unconfigured = cfg(port);
        unconfigured.host = String::new();
        let e = send_mail(&unconfigured, &SendMailOpts::default()).unwrap_err();
        assert_eq!(e.status, 400);
        assert_eq!(
            e.message,
            "SMTP is not configured \u{2014} add it in Settings"
        );

        // Closed port: bind then drop to get a likely-free port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap().port();
        drop(listener);
        let e = validate_smtp(&cfg(closed)).unwrap_err();
        assert_eq!(e.status, 0);
        assert!(
            e.message.starts_with(&format!(
                "mail server not reachable (127.0.0.1:{closed}) \u{2014} "
            )),
            "{}",
            e.message
        );
    }

    #[test]
    fn starttls_upgrades_same_socket_and_ssl_handshakes_first() {
        // STARTTLS: stub answers 220 then speaks plaintext garbage; the
        // rustls handshake on the same socket must fail (proving upgrade
        // in place, not the TS reconnect-with-greeting).
        let (port, _rx) = stub_server(vec![("STARTTLS", "220 go ahead\r\n")]);
        let mut c = cfg(port);
        c.secure = "starttls".into();
        c.user = String::new();
        let e = validate_smtp(&c).unwrap_err();
        assert_eq!(e.status, 0);
        // Implicit TLS against a plaintext stub: handshake fails at open.
        let (port2, _rx2) = stub_server(vec![]);
        let mut c2 = cfg(port2);
        c2.secure = "ssl".into();
        let e2 = validate_smtp(&c2).unwrap_err();
        assert_eq!(e2.status, 0);
        assert!(
            e2.message.starts_with("mail server not reachable"),
            "{}",
            e2.message
        );
    }

    #[test]
    fn greeting_and_rcpt_and_data_rejection() {
        // RCPT 251 accepted, DATA rejected with its message.
        let (port, _rx) = stub_server(vec![
            ("RCPT", "251 user not local\r\n"),
            ("DATA", "554 no storage\r\n"),
        ]);
        let mut c = cfg(port);
        c.user = String::new();
        let opts = SendMailOpts {
            to: vec!["shy@example.com".into()],
            subject: "hi".into(),
            text: "body".into(),
            ..Default::default()
        };
        // DATA cmd expects 354; 554 surfaces as cmd failure.
        let e = send_mail(&c, &opts).unwrap_err();
        assert_eq!(e.status, 554);
        assert_eq!(e.message, "SMTP DATA failed: 554 no storage");
    }
}

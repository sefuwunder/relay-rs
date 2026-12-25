//! Minimal IMAP client over implicit TLS (plain TCP only for the local
//! test stub, `secure: false`). Port of `src/imap.ts`: LOGIN, SELECT /
//! EXAMINE, UID SEARCH, UID FETCH of ENVELOPE / INTERNALDATE /
//! BODY.PEEK[TEXT] / full BODY.PEEK[] for attachments, literal strings
//! and nested parenthesized lists. Also the pure parsers the poller
//! leans on: RFC 2047 headers, RFC 2231 filenames, MIME text/attachment
//! extraction, Google Voice number/footer handling, quote stripping,
//! missed-call notifications.
//!
//! Wire text is handled the way the TS handles it: socket bytes decode
//! as latin1 (one char per byte), so literal payloads keep their exact
//! bytes in a String until a MIME decoder interprets them.
//!
//! Deviations, both in corners the TS gets from the JS engine:
//! - Charset decoding covers UTF-8/16 and the common single-byte
//!   encodings (windows-1252 family labels, iso-8859-1/2/15,
//!   windows-1250/1251, koi8-r/u). A valid-but-unsupported label
//!   (e.g. shift_jis, gbk) takes the TS's unknown-label fallback
//!   instead of decoding — no encoding crate under the minimal-crates
//!   rule.
//! - The TS read timeout is per-wait with writes unbounded; here the
//!   socket read/write timeouts are both 30s so a silent server cannot
//!   pin a thread (same as smtp.rs).

use crate::config::Settings;
use crate::db::now_millis;
use crate::fetch::{js_number, js_string_or_empty};
use crate::tz::local_zone;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ImapError {
    pub status: i64,
    pub message: String,
}

impl std::fmt::Display for ImapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for ImapError {}

fn ierr<T>(status: i64, message: impl Into<String>) -> Result<T, ImapError> {
    Err(ImapError {
        status,
        message: message.into(),
    })
}

#[derive(Clone, Debug)]
pub struct ImapConfig {
    pub host: String,
    /// 0 = default 993.
    pub port: u16,
    pub user: String,
    pub pass: String,
    /// Default true; false = plain TCP (test stub only).
    pub secure: bool,
    /// Mailbox polled for note-style emails. Default "Notes".
    pub notes_folder: String,
}

impl Default for ImapConfig {
    fn default() -> Self {
        ImapConfig {
            host: String::new(),
            port: 0,
            user: String::new(),
            pass: String::new(),
            secure: true,
            notes_folder: "Notes".to_string(),
        }
    }
}

impl ImapConfig {
    /// `settings.imap` as the TS passes it to the imap.ts functions
    /// (always implicit TLS there; `secure: false` is stub-only).
    pub fn from_settings(s: &Settings) -> ImapConfig {
        let field = |name: &str| js_string_or_empty(s.get("imap", name));
        let port = s.get("imap", "port").map(js_number).unwrap_or(0.0);
        ImapConfig {
            host: field("host"),
            port: if port.is_finite() && port > 0.0 {
                port.min(65535.0) as u16
            } else {
                0
            },
            user: field("user"),
            pass: field("pass"),
            secure: true,
            notes_folder: field("notes_folder"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct StarredMail {
    pub uid: String,
    pub from: String,
    pub subject: String,
    pub date: String, // YYYY-MM-DD
    pub snippet: String,
}

const READ_TIMEOUT_MS: u64 = 30_000;

// ---------- JS string helpers ----------

/// JS `\s` (regex whitespace): includes FEFF, excludes U+0085.
pub(crate) fn is_js_space(c: char) -> bool {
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

fn is_js_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// JS String.trim (WhiteSpace + line terminators).
fn js_trim(s: &str) -> &str {
    s.trim_matches(is_js_space)
}

/// JS `slice(0, n)` in UTF-16 code units; a split surrogate pair drops
/// the astral char (Rust strings cannot hold a lone surrogate).
fn slice_utf16(s: &str, n: i64) -> String {
    let total = s.encode_utf16().count() as i64;
    let end = if n < 0 {
        (total + n).max(0)
    } else {
        n.min(total)
    } as usize;
    let mut count = 0usize;
    let mut out = String::new();
    for c in s.chars() {
        let w = c.len_utf16();
        if count + w > end {
            break;
        }
        count += w;
        out.push(c);
    }
    out
}

/// JS array slice bounds for `slice(start, end)` / `slice(start)`.
fn js_slice_bounds(len: usize, start: i64, end: Option<i64>) -> (usize, usize) {
    let l = len as i64;
    let from = if start < 0 {
        (l + start).max(0)
    } else {
        start.min(l)
    };
    let to = match end {
        None => l,
        Some(e) if e < 0 => (l + e).max(0),
        Some(e) => e.min(l),
    };
    if to <= from {
        (from as usize, from as usize)
    } else {
        (from as usize, to as usize)
    }
}

fn collapse_ws(s: &str) -> String {
    // replace(/\s+/g, " ")
    let mut out = String::new();
    let mut in_ws = false;
    for c in s.chars() {
        if is_js_space(c) {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(c);
            in_ws = false;
        }
    }
    out
}

fn lower(s: &str) -> String {
    s.to_lowercase()
}

/// Case-insensitive (ASCII) prefix test at a byte position.
fn starts_ci(s: &str, pos: usize, pat: &str) -> bool {
    let (sb, pb) = (s.as_bytes(), pat.as_bytes());
    pos + pb.len() <= sb.len() && sb[pos..pos + pb.len()].eq_ignore_ascii_case(pb)
}

/// First index >= `from` where `pat` occurs, ASCII case-insensitive.
fn find_ci(s: &str, pat: &str, from: usize) -> Option<usize> {
    if pat.is_empty() {
        return Some(from.min(s.len()));
    }
    let mut i = from;
    while i + pat.len() <= s.len() {
        if s.is_char_boundary(i) && starts_ci(s, i, pat) {
            return Some(i);
        }
        i += 1;
    }
    None
}

// ---------- charset decoding (TextDecoder subset) ----------

const WIN1252_HIGH: [u32; 32] = [
    0x20ac, 0x0081, 0x201a, 0x0192, 0x201e, 0x2026, 0x2020, 0x2021, 0x02c6, 0x2030, 0x0160, 0x2039,
    0x0152, 0x008d, 0x017d, 0x008f, 0x0090, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013, 0x2014,
    0x02dc, 0x2122, 0x0161, 0x203a, 0x0153, 0x009d, 0x017e, 0x0178,
];

fn single_byte(bytes: &[u8], high: &[u32; 128]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else {
                char::from_u32(high[(b - 0x80) as usize]).unwrap_or('\u{fffd}')
            }
        })
        .collect()
}

fn latin1(bytes: &[u8]) -> String {
    bytes.iter().map(|&b| b as char).collect()
}

fn win1252(bytes: &[u8]) -> String {
    let mut high = [0u32; 128];
    for (i, h) in high.iter_mut().enumerate() {
        *h = 0x80 + i as u32;
    }
    high[..32].copy_from_slice(&WIN1252_HIGH);
    single_byte(bytes, &high)
}

/// Decode `bytes` with a WHATWG encoding label, like
/// `new TextDecoder(label).decode(bytes)`. Err = the label is unknown
/// (or unsupported here — see module note); callers take the TS catch.
fn decode_charset(label: &str, bytes: &[u8]) -> Result<String, ()> {
    let label = label
        .trim_matches(|c: char| matches!(c, '\t' | '\n' | '\u{000c}' | '\r' | ' '))
        .to_ascii_lowercase();
    match label.as_str() {
        "unicode-1-1-utf-8" | "unicode11utf8" | "unicode20utf8" | "utf-8" | "utf8"
        | "x-unicode20utf8" => {
            // TextDecoder strips a leading BOM.
            let bytes = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
        "csunicode" | "iso-10646-ucs-2" | "ucs-2" | "unicode" | "unicodefeff" | "utf-16"
        | "utf-16le" => Ok(decode_utf16(bytes, true)),
        "unicodefffe" | "utf-16be" => Ok(decode_utf16(bytes, false)),
        // WHATWG maps the whole iso-8859-1 / us-ascii label family to
        // windows-1252.
        "ansi_x3.4-1968" | "ascii" | "cp1252" | "cp819" | "csisolatin1" | "ibm819"
        | "iso-8859-1" | "iso-ir-100" | "iso8859-1" | "iso88591" | "iso_8859-1"
        | "iso_8859-1:1987" | "l1" | "latin1" | "us-ascii" | "windows-1252" | "x-cp1252" => {
            Ok(win1252(bytes))
        }
        "iso-8859-15" | "iso8859-15" | "iso885915" | "iso_8859-15" | "l9" | "latin9" => {
            // 8859-15 vs -1: A4 €, A6 Š, A8 š, B4 Ž, B8 ž, BC Œ, BD œ, BE Ÿ;
            // the C1 range decodes as controls (not windows-1252).
            let mut high = [0u32; 128];
            for (i, h) in high.iter_mut().enumerate() {
                *h = 0x80 + i as u32;
            }
            for (b, cp) in [
                (0xa4u8, 0x20ac),
                (0xa6, 0x0160),
                (0xa8, 0x0161),
                (0xb4, 0x017d),
                (0xb8, 0x017e),
                (0xbc, 0x0152),
                (0xbd, 0x0153),
                (0xbe, 0x0178),
            ] {
                high[(b - 0x80) as usize] = cp;
            }
            Ok(single_byte(bytes, &high))
        }
        "windows-1251" | "cp1251" | "x-cp1251" => Ok(decode_win1251(bytes)),
        "koi8-r" | "koi" | "koi8" | "cskoi8r" => Ok(decode_koi8(bytes, false)),
        "koi8-u" | "koi8-ru" => Ok(decode_koi8(bytes, true)),
        _ => Err(()),
    }
}

fn decode_utf16(bytes: &[u8], le: bool) -> String {
    let mut units: Vec<u16> = Vec::new();
    let mut chunks = bytes.chunks_exact(2);
    for c in &mut chunks {
        units.push(if le {
            u16::from_le_bytes([c[0], c[1]])
        } else {
            u16::from_be_bytes([c[0], c[1]])
        });
    }
    if units.first() == Some(&0xfeff) {
        units.remove(0); // BOM
    }
    let mut out = String::from_utf16_lossy(&units);
    if !chunks.remainder().is_empty() {
        out.push('\u{fffd}'); // odd trailing byte
    }
    out
}

fn decode_win1251(bytes: &[u8]) -> String {
    // 0xC0..=0xFF is А..я in order; 0xA8/0xB8 are Ё/ё.
    const HIGH: &str = "\u{0402}\u{0403}\u{201a}\u{0453}\u{201e}\u{2026}\u{2020}\u{2021}\
        \u{20ac}\u{2030}\u{0409}\u{2039}\u{040a}\u{040c}\u{040b}\u{040f}\
        \u{0452}\u{2018}\u{2019}\u{201c}\u{201d}\u{2022}\u{2013}\u{2014}\
        \u{0098}\u{2122}\u{0459}\u{203a}\u{045a}\u{045c}\u{045b}\u{045f}\
        \u{00a0}\u{040e}\u{045e}\u{0408}\u{00a4}\u{0490}\u{00a6}\u{00a7}\
        \u{0401}\u{00a9}\u{0404}\u{00ab}\u{00ac}\u{00ad}\u{00ae}\u{0407}\
        \u{00b0}\u{00b1}\u{0406}\u{0456}\u{0491}\u{00b5}\u{00b6}\u{00b7}\
        \u{0451}\u{2116}\u{0454}\u{00bb}\u{0458}\u{0405}\u{0455}\u{0457}";
    let high: Vec<char> = HIGH.chars().collect();
    bytes
        .iter()
        .map(|&b| match b {
            0..=0x7f => b as char,
            0x80..=0xbf => high[(b - 0x80) as usize],
            _ => char::from_u32(0x0410 + (b - 0xc0) as u32).unwrap(),
        })
        .collect()
}

fn decode_koi8(bytes: &[u8], ukrainian: bool) -> String {
    // KOI8-R 0xC0..=0xFF table (WHATWG index), 0x80..=0xBF box/block.
    const TABLE: &str = "\u{2500}\u{2502}\u{250c}\u{2510}\u{2514}\u{2518}\u{251c}\u{2524}\
        \u{252c}\u{2534}\u{253c}\u{2580}\u{2584}\u{2588}\u{258c}\u{2590}\
        \u{2591}\u{2592}\u{2593}\u{2320}\u{25a0}\u{2219}\u{221a}\u{2248}\
        \u{2264}\u{2265}\u{00a0}\u{2321}\u{00b0}\u{00b2}\u{00b7}\u{00f7}\
        \u{2550}\u{2551}\u{2552}\u{0451}\u{2553}\u{2554}\u{2555}\u{2556}\
        \u{2557}\u{2558}\u{2559}\u{255a}\u{255b}\u{255c}\u{255d}\u{255e}\
        \u{255f}\u{2560}\u{2561}\u{0401}\u{2562}\u{2563}\u{2564}\u{2565}\
        \u{2566}\u{2567}\u{2568}\u{2569}\u{256a}\u{256b}\u{256c}\u{00a9}\
        \u{044e}\u{0430}\u{0431}\u{0446}\u{0434}\u{0435}\u{0444}\u{0433}\
        \u{0445}\u{0438}\u{0439}\u{043a}\u{043b}\u{043c}\u{043d}\u{043e}\
        \u{043f}\u{044f}\u{0440}\u{0441}\u{0442}\u{0443}\u{0436}\u{0432}\
        \u{044c}\u{044b}\u{0437}\u{0448}\u{044d}\u{0449}\u{0447}\u{044a}\
        \u{042e}\u{0410}\u{0411}\u{0426}\u{0414}\u{0415}\u{0424}\u{0413}\
        \u{0425}\u{0418}\u{0419}\u{041a}\u{041b}\u{041c}\u{041d}\u{041e}\
        \u{041f}\u{042f}\u{0420}\u{0421}\u{0422}\u{0423}\u{0416}\u{0412}\
        \u{042c}\u{042b}\u{0417}\u{0428}\u{042d}\u{0429}\u{0427}\u{042a}";
    let table: Vec<char> = TABLE.chars().collect();
    bytes
        .iter()
        .map(|&b| {
            if b < 0x80 {
                b as char
            } else if ukrainian
                && matches!(b, 0xa4 | 0xa6 | 0xa7 | 0xb4 | 0xb6 | 0xb7 | 0xbd | 0xbe)
            {
                match b {
                    0xa4 => '\u{0454}',
                    0xa6 => '\u{0456}',
                    0xa7 => '\u{0457}',
                    0xb4 => '\u{0404}',
                    0xb6 => '\u{0406}',
                    0xb7 => '\u{0407}',
                    0xbd => '\u{0491}',
                    _ => '\u{0490}',
                }
            } else {
                table[(b - 0x80) as usize]
            }
        })
        .collect()
}

// ---------- base64 (Node Buffer.from(s, "base64") tolerance) ----------

fn base64_decode(s: &str) -> Vec<u8> {
    // Node skips anything outside the alphabet (including padding and
    // whitespace), accepts the URL-safe -_ pair, and decodes a final
    // partial group of 2-3 chars; a lone trailing char is dropped.
    let mut vals: Vec<u32> = Vec::new();
    for c in s.chars() {
        let v = match c {
            'A'..='Z' => c as u32 - 'A' as u32,
            'a'..='z' => c as u32 - 'a' as u32 + 26,
            '0'..='9' => c as u32 - '0' as u32 + 52,
            '+' | '-' => 62,
            '/' | '_' => 63,
            _ => continue,
        };
        vals.push(v);
    }
    let mut out = Vec::new();
    for chunk in vals.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let n = (chunk[0] << 18)
            | (chunk[1] << 12)
            | (chunk.get(2).copied().unwrap_or(0) << 6)
            | chunk.get(3).copied().unwrap_or(0);
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    out
}

// ---------- RFC 2047 encoded-word decoding ----------

fn decode_q(s: &str, charset: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut bytes: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '_' {
            bytes.push(0x20);
            i += 1;
            continue;
        }
        if c == '=' && i + 2 < chars.len() {
            // parseInt(slice, 16): leading space/sign allowed, stops at
            // the first non-hex char; NaN only when no hex digit at all.
            let pair: String = chars[i + 1..i + 3].iter().collect();
            if let Some(h) = parse_int_radix16(&pair) {
                bytes.push((h & 0xff) as u8);
                i += 3;
                continue;
            }
        }
        bytes.push((c as u32 & 0xff) as u8);
        i += 1;
    }
    decode_charset(if charset.is_empty() { "utf-8" } else { charset }, &bytes)
        .unwrap_or_else(|_| s.to_string())
}

fn parse_int_radix16(s: &str) -> Option<i64> {
    let t = s.trim_start_matches(is_js_space);
    let (sign, t) = match t.strip_prefix('-') {
        Some(rest) => (-1i64, rest),
        None => (1, t.strip_prefix('+').unwrap_or(t)),
    };
    let mut val: i64 = 0;
    let mut any = false;
    for c in t.chars() {
        match c.to_digit(16) {
            Some(d) => {
                val = val * 16 + d as i64;
                any = true;
            }
            None => break,
        }
    }
    any.then_some(sign * val)
}

/// `decodeHeader`: replace every `=?charset?Q|B?text?=` encoded word.
pub fn decode_header(v: &str) -> String {
    let chars: Vec<(usize, char)> = v.char_indices().collect();
    let mut out = String::new();
    let mut i = 0usize; // char index
    let mut copied = 0usize; // byte index copied into out
    while i < chars.len() {
        if chars[i].1 == '=' && i + 1 < chars.len() && chars[i + 1].1 == '?' {
            if let Some((cs, enc, text, end)) = match_encoded_word(v, chars[i].0) {
                out.push_str(&v[copied..chars[i].0]);
                let decoded = if enc.eq_ignore_ascii_case("B") {
                    decode_charset(
                        if cs.is_empty() { "utf-8" } else { &cs },
                        &base64_decode(&text),
                    )
                    .unwrap_or_else(|_| text.clone())
                } else {
                    decode_q(&text, &cs)
                };
                out.push_str(&decoded);
                copied = end;
                while i < chars.len() && chars[i].0 < end {
                    i += 1;
                }
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&v[copied..]);
    out
}

/// Match `=\?([^?]+)\?([qQbB])\?([^?]*)\?=` at byte `start`.
/// Returns (charset, enc, text, end byte).
fn match_encoded_word(v: &str, start: usize) -> Option<(String, String, String, usize)> {
    let rest = &v[start + 2..];
    let q1 = rest.find('?')?;
    if q1 == 0 {
        return None;
    }
    let cs = &rest[..q1];
    let after = &rest[q1 + 1..];
    let mut ait = after.chars();
    let enc = ait.next()?;
    if !matches!(enc, 'q' | 'Q' | 'b' | 'B') {
        return None;
    }
    let after = &after[enc.len_utf8()..];
    let after = after.strip_prefix('?')?;
    let q2 = after.find('?')?;
    let text = &after[..q2];
    let tail = &after[q2..];
    if !tail.starts_with("?=") {
        return None;
    }
    let end = v.len() - tail.len() + 2;
    Some((cs.to_string(), enc.to_string(), text.to_string(), end))
}

// ---------- tiny IMAP list parser ----------

#[derive(Clone, Debug, PartialEq)]
pub enum ImapValue {
    Null,
    Num(f64),
    Str(String),
    List(Vec<ImapValue>),
}

impl ImapValue {
    fn truthy(&self) -> bool {
        match self {
            ImapValue::Null => false,
            ImapValue::Num(n) => *n != 0.0 && !n.is_nan(),
            ImapValue::Str(s) => !s.is_empty(),
            ImapValue::List(_) => true,
        }
    }

    /// JS `String(value)`.
    fn js_string(&self) -> String {
        match self {
            ImapValue::Null => "null".to_string(),
            ImapValue::Num(n) => js_num_string(*n),
            ImapValue::Str(s) => s.clone(),
            ImapValue::List(items) => items
                .iter()
                .map(|v| match v {
                    ImapValue::Null => String::new(),
                    other => other.js_string(),
                })
                .collect::<Vec<_>>()
                .join(","),
        }
    }

    fn as_list(&self) -> Option<&[ImapValue]> {
        match self {
            ImapValue::List(items) => Some(items),
            _ => None,
        }
    }
}

fn js_num_string(n: f64) -> String {
    if n.is_nan() {
        return "NaN".to_string();
    }
    if n.is_infinite() {
        return if n > 0.0 { "Infinity" } else { "-Infinity" }.to_string();
    }
    if n == n.trunc() && n.abs() < 1e21 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// Parse one IMAP value (atom, quoted string, NIL, parenthesized list);
/// returns the value plus the unconsumed remainder. Literals arrive
/// already merged into the line as `{N}\n<payload>`.
pub fn parse_imap_value(s: &str) -> (ImapValue, String) {
    parse_imap_value_depth(s, 0)
}

fn parse_imap_value_depth(s: &str, depth: usize) -> (ImapValue, String) {
    let s = s.trim_start_matches(is_js_space);
    if s.is_empty() || depth > 512 {
        return (ImapValue::Null, s.to_string());
    }
    let c = s.chars().next().unwrap();
    if c == '(' {
        let mut out = Vec::new();
        let mut rest = &s[1..];
        loop {
            rest = rest.trim_start_matches(is_js_space);
            if rest.is_empty() {
                break; // unbalanced — best effort
            }
            if rest.starts_with(')') {
                return (ImapValue::List(out), rest[1..].to_string());
            }
            let (v, r) = parse_imap_value_depth(rest, depth + 1);
            out.push(v);
            // r is a suffix of rest (or a fresh string equal to one).
            let consumed = rest.len() - r.len();
            rest = &rest[consumed..];
        }
        return (ImapValue::List(out), rest.to_string());
    }
    if c == '"' {
        let mut acc = String::new();
        let mut it = s[1..].char_indices();
        while let Some((i, ch)) = it.next() {
            if ch == '\\' {
                if let Some((_, next)) = it.next() {
                    acc.push(next);
                    continue;
                }
                break;
            }
            if ch == '"' {
                return (ImapValue::Str(acc), s[1 + i + 1..].to_string());
            }
            acc.push(ch);
        }
        return (ImapValue::Str(acc), String::new());
    }
    // /^(NIL|\d+|[^\s()"\]]+)/i — alternation order matters: "NILX"
    // parses as NIL + "X", "123abc" as 123 + "abc".
    if starts_ci(s, 0, "NIL") {
        return (ImapValue::Null, s[3..].to_string());
    }
    let digit_len = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len > 0 {
        let n: f64 = s[..digit_len].parse().unwrap_or(0.0);
        return (ImapValue::Num(n), s[digit_len..].to_string());
    }
    let atom_len = s
        .char_indices()
        .find(|(_, ch)| is_js_space(*ch) || matches!(ch, '(' | ')' | '"' | ']'))
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    if atom_len > 0 {
        return (
            ImapValue::Str(s[..atom_len].to_string()),
            s[atom_len..].to_string(),
        );
    }
    (ImapValue::Null, s[c.len_utf8()..].to_string())
}

fn addr_text(addr: &ImapValue) -> String {
    // address = (display-name route mailbox host)
    let Some(items) = addr.as_list() else {
        return String::new();
    };
    let get = |i: usize| items.get(i).cloned().unwrap_or(ImapValue::Null);
    let (name, mailbox, host) = (get(0), get(2), get(3));
    let email = if mailbox.truthy() && host.truthy() {
        format!("{}@{}", mailbox.js_string(), host.js_string())
    } else if mailbox.truthy() {
        mailbox.js_string()
    } else {
        String::new()
    };
    let name_str = if name.truthy() {
        name.js_string()
    } else {
        String::new()
    };
    let n = decode_header(&name_str);
    if !n.is_empty() && !email.is_empty() && n != email {
        format!("{n} <{email}>")
    } else {
        email
    }
}

// INTERNALDATE "15-Sep-2026 10:23:45 +0000" → "2026-09-15"
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// Find the first `(\d{1,2})-([A-Za-z]{3})-(\d{4})` match; returns
/// (day, month 0-11 or None when the name is bogus, year, match end).
fn find_internal_date(d: &str) -> Option<(String, Option<usize>, String, usize)> {
    find_internal_date_from(d, 0)
}

fn find_internal_date_from(d: &str, from: usize) -> Option<(String, Option<usize>, String, usize)> {
    let b = d.as_bytes();
    let mut i = from;
    while i < b.len() {
        if b[i].is_ascii_digit() {
            // \d{1,2} is greedy: try 2 digits, then 1.
            for ndig in [2usize, 1] {
                let j = i + ndig;
                if j + 9 <= b.len()
                    && b[j] == b'-'
                    && b[j + 1..j + 4].iter().all(|c| c.is_ascii_alphabetic())
                    && b[j + 4] == b'-'
                    && b[j + 5..j + 9].iter().all(|c| c.is_ascii_digit())
                {
                    let day = d[i..j].to_string();
                    let mon_raw = &d[j + 1..j + 4];
                    let mon_norm = format!(
                        "{}{}",
                        mon_raw[..1].to_ascii_uppercase(),
                        mon_raw[1..].to_ascii_lowercase()
                    );
                    let mon = MONTH_NAMES.iter().position(|m| *m == mon_norm);
                    return Some((day, mon, d[j + 5..j + 9].to_string(), j + 9));
                }
            }
        }
        i += 1;
    }
    None
}

pub fn internal_date_to_iso(d: &str) -> String {
    match find_internal_date(d) {
        Some((day, Some(mon), year, _)) => {
            format!("{year}-{:02}-{:0>2}", mon + 1, day)
        }
        _ => String::new(),
    }
}

/// INTERNALDATE → full ISO UTC timestamp; "" when unparseable. The
/// zone offset in the source is ignored, exactly as in the TS.
pub fn internal_date_time_to_iso(d: &str) -> String {
    // The TS regex scans for the first date *with* a time after it.
    let mut from = 0;
    while let Some((day, mon, year, end)) = find_internal_date_from(d, from) {
        let rest = &d[end..];
        // \s+(\d{2}):(\d{2}):(\d{2})
        let trimmed = rest.trim_start_matches(is_js_space);
        if trimmed.len() < rest.len() && trimmed.len() >= 8 {
            let t = &trimmed.as_bytes()[..8];
            let shape = t[0].is_ascii_digit()
                && t[1].is_ascii_digit()
                && t[2] == b':'
                && t[3].is_ascii_digit()
                && t[4].is_ascii_digit()
                && t[5] == b':'
                && t[6].is_ascii_digit()
                && t[7].is_ascii_digit();
            if shape {
                return match mon {
                    Some(mon) => format!("{year}-{:02}-{:0>2}T{}Z", mon + 1, day, &trimmed[..8]),
                    None => internal_date_to_iso(d),
                };
            }
        }
        from = end - (day.len() + 9) + 1; // regex rescans from match start + 1
    }
    internal_date_to_iso(d)
}

// ---------- connection ----------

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

struct Conn {
    stream: Option<Stream>,
    buf: Vec<u8>,
    lines: VecDeque<String>,
    closed_err: Option<String>,
}

impl Conn {
    fn new() -> Conn {
        Conn {
            stream: None,
            buf: Vec::new(),
            lines: VecDeque::new(),
            closed_err: None,
        }
    }

    fn open(&mut self, host: &str, port: u16, secure: bool) -> Result<(), ImapError> {
        let deadline = Instant::now() + Duration::from_millis(READ_TIMEOUT_MS);
        let unreachable = |msg: String| ImapError {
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
        let timeout = Duration::from_millis(READ_TIMEOUT_MS);
        tcp.set_read_timeout(Some(timeout)).ok();
        tcp.set_write_timeout(Some(timeout)).ok();
        tcp.set_nodelay(true).ok();
        if secure {
            let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                .map_err(|_| unreachable("connection failed".to_string()))?;
            let conn = rustls::ClientConnection::new(tls_config(), server_name)
                .map_err(|_| unreachable("connection failed".to_string()))?;
            let mut stream = rustls::StreamOwned::new(conn, tcp);
            // Force the handshake now so TLS failures surface at
            // connect time, like Bun's connect({tls}).
            while stream.conn.is_handshaking() {
                stream
                    .conn
                    .complete_io(&mut stream.sock)
                    .map_err(|e| unreachable(e.to_string()))?;
            }
            self.stream = Some(Stream::Tls(Box::new(stream)));
        } else {
            self.stream = Some(Stream::Plain(tcp));
        }
        Ok(())
    }

    /// Pull complete lines out of the byte buffer, merging a trailing
    /// `{N}` literal into its line as `{N}\n<payload>` (the TS Conn).
    fn drain_lines(&mut self) {
        loop {
            let Some(idx) = self.buf.windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let line = latin1(&self.buf[..idx]);
            let rest_len = self.buf.len() - (idx + 2);
            if let Some(n) = literal_len(&line) {
                if rest_len < n {
                    break; // wait for the full literal
                }
                let lit = latin1(&self.buf[idx + 2..idx + 2 + n]);
                self.buf.drain(..idx + 2 + n);
                self.lines.push_back(format!("{line}\n{lit}"));
                continue;
            }
            self.buf.drain(..idx + 2);
            self.lines.push_back(line);
        }
    }

    fn read_line(&mut self) -> Result<String, ImapError> {
        loop {
            self.drain_lines();
            if let Some(line) = self.lines.pop_front() {
                return Ok(line);
            }
            if let Some(err) = &self.closed_err {
                return ierr(0, err.clone());
            }
            let mut chunk = [0u8; 16384];
            let stream = self.stream.as_mut().expect("open before read");
            match stream.read(&mut chunk) {
                Ok(0) => {
                    self.closed_err = Some("connection closed by server".to_string());
                }
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::TimedOut =>
                {
                    return ierr(0, "mail server timed out waiting for a reply");
                }
                Err(e) => {
                    self.closed_err = Some(e.to_string());
                }
            }
        }
    }

    fn write(&mut self, s: &str) -> Result<(), ImapError> {
        let stream = self.stream.as_mut().expect("open before write");
        stream
            .write_all(s.as_bytes())
            .and_then(|_| stream.flush())
            .map_err(|e| ImapError {
                status: 0,
                message: e.to_string(),
            })
    }

    /// Send one tagged command; return the response lines through the
    /// tagged OK.
    fn cmd(&mut self, tag: &str, command: &str) -> Result<Vec<String>, ImapError> {
        self.write(&format!("{tag} {command}\r\n"))?;
        let mut out: Vec<String> = Vec::new();
        loop {
            let line = self.read_line()?;
            if let Some(rest) = line.strip_prefix(&format!("{tag} ")) {
                if starts_ci(rest, 0, "OK")
                    && rest[2..]
                        .chars()
                        .next()
                        .map(|c| !is_js_word(c))
                        .unwrap_or(true)
                {
                    return Ok(out);
                }
                let mut msg = rest;
                for kw in ["NO", "BAD"] {
                    if starts_ci(msg, 0, kw) {
                        let after = &msg[kw.len()..];
                        msg = after.trim_start_matches(is_js_space);
                        break;
                    }
                }
                let msg = js_trim(msg);
                let authish = ["auth", "login", "credential", "password", "username"]
                    .iter()
                    .any(|w| find_ci(msg, w, 0).is_some());
                return ierr(
                    if authish { 401 } else { 502 },
                    format!(
                        "mail server refused: {}",
                        if msg.is_empty() { rest } else { msg }
                    ),
                );
            }
            out.push(line);
        }
    }

    fn close(&mut self) {
        if self.stream.is_some() {
            let _ = self.write("a999 LOGOUT\r\n");
            self.stream = None; // drop closes the socket
        }
    }
}

/// `\{(\d+)\}$` at the end of a line.
fn literal_len(line: &str) -> Option<usize> {
    let inner = line.strip_suffix('}')?;
    let open = inner.rfind('{')?;
    let digits = &inner[open + 1..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn cfg_ok(c: &ImapConfig) -> Result<ImapConfig, ImapError> {
    let host = js_trim(&c.host).to_string();
    let user = js_trim(&c.user).to_string();
    if host.is_empty() {
        return ierr(400, "mail host is required");
    }
    if user.is_empty() {
        return ierr(400, "mail username is required");
    }
    if c.pass.is_empty() {
        return ierr(400, "mail password is required");
    }
    Ok(ImapConfig {
        host,
        port: if c.port > 0 { c.port } else { 993 },
        user,
        pass: c.pass.clone(),
        secure: c.secure,
        notes_folder: c.notes_folder.clone(),
    })
}

fn qstr(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Connect and log in without selecting a mailbox.
fn connect_and_login(cfg0: &ImapConfig) -> Result<(Conn, ImapConfig), ImapError> {
    let cfg = cfg_ok(cfg0)?;
    let mut conn = Conn::new();
    conn.open(&cfg.host, cfg.port, cfg.secure)?;
    let result = (|| {
        let greet = conn.read_line()?;
        let greet_ok = starts_ci(&greet, 0, "* OK"); // /\^\* OK/i, no boundary
        if !greet_ok {
            return ierr(
                502,
                format!(
                    "mail server did not greet properly: {}",
                    slice_utf16(&greet, 80)
                ),
            );
        }
        conn.cmd(
            "a001",
            &format!("LOGIN {} {}", qstr(&cfg.user), qstr(&cfg.pass)),
        )?;
        Ok(())
    })();
    match result {
        Ok(()) => Ok((conn, cfg)),
        Err(e) => {
            conn.close();
            Err(e)
        }
    }
}

/// Connect, log in, select a mailbox (INBOX by default).
fn login(cfg0: &ImapConfig, mailbox: &str) -> Result<Conn, ImapError> {
    let (mut conn, _) = connect_and_login(cfg0)?;
    match conn.cmd("a002", &format!("SELECT {}", qstr(mailbox))) {
        Ok(_) => Ok(conn),
        Err(e) => {
            conn.close();
            Err(e)
        }
    }
}

/// Validate credentials: log in and SELECT INBOX, then disconnect.
pub fn validate_imap(cfg: &ImapConfig) -> Result<(), ImapError> {
    let mut conn = login(cfg, "INBOX")?;
    conn.close();
    Ok(())
}

fn parse_search_uids(lines: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for line in lines {
        // /^\* SEARCH\s*(.*)$/i — note \s* eats into the capture, and
        // "SEARCHX" still matches with capture "X".
        if starts_ci(line, 0, "* SEARCH") {
            let rest = line[8..].trim_start_matches(is_js_space);
            if !js_trim(rest).is_empty() {
                out.extend(
                    js_trim(rest)
                        .split(is_js_space)
                        .filter(|t| !t.is_empty())
                        .map(|t| t.to_string()),
                );
            }
        }
    }
    out
}

// ---------- envelope / snippet fetching ----------

#[derive(Clone, Debug, Default)]
pub struct MailEnvelope {
    pub from: String,
    pub subject: String,
    pub date: String,
    pub message_id: String,
    /// Recipient emails from the envelope to/cc lists.
    pub to: Vec<String>,
    /// Full INTERNALDATE timestamp as ISO UTC ("" when unparseable).
    pub date_time: String,
}

fn env_get<'a>(envs: &'a [(String, MailEnvelope)], uid: &str) -> Option<&'a MailEnvelope> {
    envs.iter().find(|(u, _)| u == uid).map(|(_, e)| e)
}

fn map_set<V>(map: &mut Vec<(String, V)>, key: String, value: V) {
    if let Some(slot) = map.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = value;
    } else {
        map.push((key, value));
    }
}

fn is_fetch_line(line: &str) -> bool {
    // /^\* \d+ FETCH/i
    if !line.starts_with("* ") {
        return false;
    }
    let rest = &line[2..];
    let ndig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    ndig > 0 && starts_ci(rest, ndig, " FETCH")
}

/// Group response lines into per-message blocks: a new FETCH line
/// flushes the previous block.
fn fetch_blocks(lines: &[String]) -> Vec<Vec<String>> {
    let mut blocks: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    for line in lines {
        if is_fetch_line(line) && !cur.is_empty() {
            blocks.push(std::mem::take(&mut cur));
        }
        cur.push(line.clone());
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    blocks
}

/// Fetch envelopes for a batch of UIDs; partial results on parse issues.
/// Insertion-ordered (uid, envelope) pairs, like the TS Map.
fn fetch_envelopes(
    conn: &mut Conn,
    tag: &str,
    uids: &[String],
) -> Result<Vec<(String, MailEnvelope)>, ImapError> {
    let mut out: Vec<(String, MailEnvelope)> = Vec::new();
    let lines = conn.cmd(
        tag,
        &format!("UID FETCH {} (UID INTERNALDATE ENVELOPE)", uids.join(",")),
    )?;
    for block in fetch_blocks(&lines) {
        let joined = block.join("\r\n");
        // /\* \d+ FETCH \((.*)\)$/s — greedy to the final paren.
        let Some(body) = fetch_body(&joined) else {
            continue;
        };
        // Split "KEY value" pairs at top level.
        let mut parts: Vec<(String, ImapValue)> = Vec::new();
        let mut rest = body.as_str();
        while !js_trim(rest).is_empty() {
            // /^\s*([A-Z.\[\]<>\d]+)\s*/i
            let trimmed = rest.trim_start_matches(is_js_space);
            let klen = trimmed
                .bytes()
                .take_while(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'[' | b']' | b'<' | b'>')
                })
                .count();
            if klen == 0 {
                break;
            }
            let key = trimmed[..klen].to_ascii_uppercase();
            rest = trimmed[klen..].trim_start_matches(is_js_space);
            if rest.starts_with('{') {
                // /^\{(\d+)\}\r?\n?/
                let Some(close) = rest.find('}') else { break };
                let digits = &rest[1..close];
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    break;
                }
                let n: usize = digits.parse().unwrap_or(0);
                let mut after = &rest[close + 1..];
                if let Some(stripped) = after.strip_prefix("\r\n") {
                    after = stripped;
                } else if let Some(stripped) = after.strip_prefix('\n') {
                    after = stripped;
                }
                let payload = slice_utf16(after, n as i64);
                let consumed = payload.len();
                map_set(&mut parts, key, ImapValue::Str(payload));
                rest = &after[consumed..];
            } else {
                let (v, r) = parse_imap_value(rest);
                map_set(&mut parts, key, v);
                rest = &rest[rest.len() - r.len()..];
            }
        }
        let part = |k: &str| {
            parts
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        };
        let uid = part("UID")
            .map(|v| v.js_string_or_empty())
            .unwrap_or_default();
        if uid.is_empty() {
            continue;
        }
        let mut env = part("ENVELOPE").unwrap_or(ImapValue::Null);
        if let ImapValue::Str(s) = &env {
            let (v, _) = parse_imap_value(js_trim(s));
            env = v;
        }
        let mut mail = MailEnvelope::default();
        if let Some(items) = env.as_list().map(|l| l.to_vec()) {
            let get = |i: usize| items.get(i).cloned().unwrap_or(ImapValue::Null);
            mail.subject = js_trim(&decode_header(&get(1).js_string_or_empty())).to_string();
            if let Some(from_list) = get(2).as_list() {
                mail.from = from_list
                    .iter()
                    .map(addr_text)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            let internal_date = match part("INTERNALDATE") {
                Some(ImapValue::Null) | None => get(0).js_string_or_empty(),
                Some(v) => v.js_string(),
            };
            mail.date = internal_date_to_iso(&internal_date);
            mail.date_time = internal_date_time_to_iso(&internal_date);
            if let ImapValue::Str(mid) = get(9) {
                if !mid.eq_ignore_ascii_case("NIL") {
                    mail.message_id = js_trim(&mid).to_string();
                }
            }
            mail.to = envelope_addrs(&items).into_iter().map(|a| a.1).collect();
        } else {
            let internal_date = part("INTERNALDATE")
                .map(|v| v.js_string_or_empty())
                .unwrap_or_default();
            mail.date = internal_date_to_iso(&internal_date);
            mail.date_time = internal_date_time_to_iso(&internal_date);
        }
        map_set(&mut out, uid, mail);
    }
    Ok(out)
}

/// The `(.*)` of `/\* \d+ FETCH \((.*)\)$/s`, when it matches.
fn fetch_body(joined: &str) -> Option<String> {
    let mut from = 0;
    while let Some(pos) = joined[from..].find("* ") {
        let start = from + pos;
        let rest = &joined[start + 2..];
        let ndig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if ndig > 0 && starts_ci(rest, ndig, " FETCH (") && joined.ends_with(')') {
            let body_start = start + 2 + ndig + " FETCH (".len();
            return Some(joined[body_start..joined.len() - 1].to_string());
        }
        from = start + 1;
    }
    None
}

impl ImapValue {
    /// JS `String(value ?? "")`.
    fn js_string_or_empty(&self) -> String {
        match self {
            ImapValue::Null => String::new(),
            other => other.js_string(),
        }
    }
}

/// Literal payload after the first `{N}\n` marker, sliced to N.
fn literal_payload(joined: &str, crlf_ok: bool) -> String {
    literal_payload_opt(joined, crlf_ok).unwrap_or_default()
}

fn literal_payload_opt(joined: &str, crlf_ok: bool) -> Option<String> {
    let mut from = 0;
    while let Some(open) = joined[from..].find('{') {
        let start = from + open;
        if let Some(close_rel) = joined[start..].find('}') {
            let digits = &joined[start + 1..start + close_rel];
            let after = &joined[start + close_rel + 1..];
            let payload_start = if let Some(stripped) = after.strip_prefix('\n') {
                Some(joined.len() - stripped.len())
            } else if crlf_ok {
                after
                    .strip_prefix("\r\n")
                    .map(|stripped| joined.len() - stripped.len())
            } else {
                None
            };
            if !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && payload_start.is_some()
            {
                let n: i64 = digits.parse().unwrap_or(0);
                return Some(slice_utf16(&joined[payload_start.unwrap()..], n));
            }
        }
        from = start + 1;
    }
    None
}

/// First `UID (\d+)` in the text (case-insensitive).
fn uid_in(joined: &str) -> Option<String> {
    let mut from = 0;
    while let Some(pos) = find_ci(joined, "UID ", from) {
        let rest = &joined[pos + 4..];
        let ndig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if ndig > 0 {
            return Some(rest[..ndig].to_string());
        }
        from = pos + 1;
    }
    None
}

/// Strip a leading MIME header block (up to the first blank line).
fn strip_header_block(text: &str) -> String {
    // /\r?\n\r?\n/ first match
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\n' {
            let mut j = i + 1;
            if j < b.len() && b[j] == b'\r' {
                j += 1;
            }
            if j < b.len() && b[j] == b'\n' {
                return text[j + 1..].to_string();
            }
        }
        i += 1;
    }
    text.to_string()
}

// Best-effort text snippets; a failure here never fails the import.
// The fetch window is deliberately larger than the final snippet:
// multipart mail (e.g. Google Voice forwards) needs the whole
// text/plain part present to base64-decode cleanly.
const TEXT_FETCH_BYTES: usize = 8192;

fn fetch_snippets(
    conn: &mut Conn,
    tag: &str,
    uids: &[String],
    max_chars: i64,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let lines = match conn.cmd(
        tag,
        &format!(
            "UID FETCH {} (UID BODY.PEEK[TEXT]<0.{TEXT_FETCH_BYTES}>)",
            uids.join(",")
        ),
    ) {
        Ok(lines) => lines,
        Err(_) => return out, // snippet fetch is optional
    };
    for block in fetch_blocks(&lines) {
        let joined = block.join("\r\n");
        let Some(uid) = uid_in(&joined) else { continue };
        let mut text = literal_payload(&joined, false);
        text = match decode_mime_text(&text) {
            Some(mime) => mime,
            None => strip_header_block(&text),
        };
        text = strip_gv_footer(&text);
        text = slice_utf16(js_trim(&collapse_ws(&text)), max_chars);
        if !text.is_empty() {
            map_set(&mut out, uid, text);
        }
    }
    out
}

/// Fetch up to maxChars of plain text for one UID; "" on any failure.
fn fetch_text_plain(conn: &mut Conn, tag: &str, uid: &str, max_chars: i64) -> String {
    let lines = match conn.cmd(
        tag,
        &format!("UID FETCH {uid} (UID BODY.PEEK[TEXT]<0.{max_chars}>)"),
    ) {
        Ok(lines) => lines,
        Err(_) => return String::new(),
    };
    let joined = lines.join("\r\n");
    let mut text = literal_payload(&joined, true);
    text = match decode_mime_text(&text) {
        Some(mime) => mime,
        None => strip_header_block(&text),
    };
    text = strip_gv_footer(&text);
    if has_html_tag(&text) {
        text = strip_html_tags(&text);
        text = replace_ci(&text, "&nbsp;", " ");
        text = replace_ci(&text, "&amp;", "&");
        text = replace_ci(&text, "&lt;", "<");
        text = replace_ci(&text, "&gt;", ">");
    }
    slice_utf16(js_trim(&collapse_ws(&text)), max_chars)
}

/// /<\/?(html|body|div|p|br|table|span)\b/i
fn has_html_tag(text: &str) -> bool {
    let b = text.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'<' {
            let mut j = i + 1;
            if j < b.len() && b[j] == b'/' {
                j += 1;
            }
            for tag in ["html", "body", "div", "p", "br", "table", "span"] {
                if starts_ci(text, j, tag) {
                    let after = text[j + tag.len()..].chars().next();
                    if after.map(|c| !is_js_word(c)).unwrap_or(true) {
                        return true;
                    }
                }
            }
        }
        i += 1;
    }
    false
}

/// replace(/<[^>]*>/g, " ")
fn strip_html_tags(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(open) = rest.find('<') {
        if let Some(close_rel) = rest[open..].find('>') {
            out.push_str(&rest[..open]);
            out.push(' ');
            rest = &rest[open + close_rel + 1..];
        } else {
            break;
        }
    }
    out.push_str(rest);
    out
}

fn replace_ci(text: &str, pat: &str, replacement: &str) -> String {
    let mut out = String::new();
    let mut from = 0;
    while let Some(pos) = find_ci(text, pat, from) {
        out.push_str(&text[from..pos]);
        out.push_str(replacement);
        from = pos + pat.len();
    }
    out.push_str(&text[from..]);
    out
}

/// Fetch up to maxChars of decoded plain text for one INBOX UID; ""
/// on any failure after login (a login failure itself throws).
pub fn fetch_inbox_body(cfg0: &ImapConfig, uid: &str, max_chars: i64) -> Result<String, ImapError> {
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| {
        conn.cmd("r001", "SELECT INBOX")?;
        Ok(fetch_text_plain(&mut conn, "r002", uid, max_chars))
    })();
    conn.close();
    result
}

/// ENVELOPE message-id for one INBOX UID; "" on any failure after
/// login (a login failure itself throws).
pub fn fetch_inbox_message_id(cfg0: &ImapConfig, uid: &str) -> Result<String, ImapError> {
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| -> Result<String, ImapError> {
        conn.cmd("q001", "SELECT INBOX")?;
        let envs = fetch_envelopes(&mut conn, "q002", &[uid.to_string()])?;
        Ok(env_get(&envs, uid)
            .map(|e| e.message_id.clone())
            .unwrap_or_default())
    })()
    .unwrap_or_default();
    conn.close();
    Ok(result)
}

#[derive(Clone, Debug)]
pub struct EmailContext {
    pub mailbox: String, // "inbox" | "sent"
    pub uid: String,
    pub message_id: String,
    pub from: String,
    pub subject: String,
    pub date: String,      // ISO
    pub body: String,      // plain text
    pub direction: String, // "in" | "out"
}

/// Newest email (inbox or sent) involving `email`, used to pre-populate
/// an empty conversation. Read-only: SELECT/EXAMINE and BODY.PEEK
/// fetches never set \Seen.
pub fn latest_email_with(
    cfg0: &ImapConfig,
    email: &str,
    max_body_chars: i64,
) -> Result<Option<EmailContext>, ImapError> {
    let addr = lower(js_trim(email));
    if !valid_emailish(&addr) {
        return Ok(None);
    }
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| -> Result<Option<EmailContext>, ImapError> {
        let sent_name = find_sent_mailbox(&mut conn).ok().flatten();
        let mut boxes: Vec<(String, &'static str)> = vec![("INBOX".to_string(), "inbox")];
        if let Some(sent) = &sent_name {
            if !sent.eq_ignore_ascii_case("INBOX") {
                boxes.push((sent.clone(), "sent"));
            }
        }
        // (kind, box, uid, from, subject, date, message_id)
        let mut best: Option<(&'static str, String, String, String, String, String, String)> = None;
        for (box_name, kind) in &boxes {
            conn.cmd(
                "e001",
                &format!(
                    "{} {}",
                    if *kind == "inbox" {
                        "SELECT"
                    } else {
                        "EXAMINE"
                    },
                    qstr(box_name)
                ),
            )?;
            let uids = parse_search_uids(&conn.cmd(
                "e002",
                &format!("UID SEARCH OR FROM {} TO {}", qstr(&addr), qstr(&addr)),
            )?);
            if uids.is_empty() {
                continue;
            }
            let (from, to) = js_slice_bounds(uids.len(), -3, None);
            let tail = &uids[from..to];
            let envs = fetch_envelopes(&mut conn, "e003", tail)?;
            for u in tail {
                let Some(e) = env_get(&envs, u) else { continue };
                if e.date.is_empty() {
                    continue;
                }
                if best.as_ref().map(|b| e.date >= b.5).unwrap_or(true) {
                    best = Some((
                        kind,
                        box_name.clone(),
                        u.clone(),
                        e.from.clone(),
                        e.subject.clone(),
                        e.date.clone(),
                        e.message_id.clone(),
                    ));
                }
            }
        }
        let Some((kind, box_name, uid, from, subject, date, message_id)) = best else {
            return Ok(None);
        };
        conn.cmd(
            "e004",
            &format!(
                "{} {}",
                if kind == "inbox" { "SELECT" } else { "EXAMINE" },
                qstr(&box_name)
            ),
        )?;
        let body = fetch_text_plain(&mut conn, "e005", &uid, max_body_chars);
        Ok(Some(EmailContext {
            mailbox: kind.to_string(),
            uid,
            message_id,
            direction: if lower(&extract_email(&from)) == addr {
                "in".to_string()
            } else {
                "out".to_string()
            },
            from,
            subject,
            date,
            body,
        }))
    })();
    conn.close();
    result
}

/// /^[^\s@]+@[^\s@]+\.[^\s@]+$/
fn valid_emailish(addr: &str) -> bool {
    let mut parts = addr.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    if local.is_empty() || local.chars().any(is_js_space) {
        return false;
    }
    // domain: [^\s@]+\.[^\s@]+ — some dot with non-empty, spaceless sides
    if domain.chars().any(is_js_space) {
        return false;
    }
    domain
        .char_indices()
        .any(|(i, c)| c == '.' && i > 0 && i + 1 < domain.len())
}

#[derive(Clone, Debug, Default)]
pub struct EnvelopeLookup {
    pub from: String,
    pub to: Vec<String>,
}

/// Find emails by Message-ID across INBOX and the Sent mailbox.
/// Read-only: EXAMINE and BODY.PEEK envelope fetches, so no flags
/// change. Returns (queried Message-ID, sender + recipients) pairs in
/// the order found.
pub fn lookup_envelopes_by_message_id(
    cfg0: &ImapConfig,
    message_ids: &[String],
) -> Result<Vec<(String, EnvelopeLookup)>, ImapError> {
    let mut ids: Vec<String> = Vec::new();
    for raw in message_ids {
        let cleaned = js_trim(&strip_crlf_runs(raw)).to_string();
        if !cleaned.is_empty() && !ids.contains(&cleaned) {
            ids.push(cleaned);
        }
    }
    let mut out: Vec<(String, EnvelopeLookup)> = Vec::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| -> Result<(), ImapError> {
        let sent_name = find_sent_mailbox(&mut conn).ok().flatten();
        let mut boxes = vec!["INBOX".to_string()];
        if let Some(sent) = &sent_name {
            if !sent.eq_ignore_ascii_case("INBOX") {
                boxes.push(sent.clone());
            }
        }
        let mut tag = 0;
        for box_name in &boxes {
            tag += 1;
            conn.cmd(&format!("mi{tag}"), &format!("EXAMINE {}", qstr(box_name)))?;
            // One SEARCH per Message-ID, then a single batched envelope
            // fetch for everything found in this box.
            let mut hit_to_id: Vec<(String, String)> = Vec::new();
            for mid in &ids {
                if out.iter().any(|(k, _)| k == mid) {
                    continue; // already found in an earlier box
                }
                tag += 1;
                let uids = parse_search_uids(&conn.cmd(
                    &format!("mi{tag}"),
                    &format!("UID SEARCH HEADER Message-ID {}", qstr(mid)),
                )?);
                for u in uids.iter().take(3) {
                    map_set(&mut hit_to_id, u.clone(), mid.clone());
                }
            }
            if hit_to_id.is_empty() {
                continue;
            }
            tag += 1;
            let hit_uids: Vec<String> = hit_to_id.iter().map(|(u, _)| u.clone()).collect();
            let envs = fetch_envelopes(&mut conn, &format!("mi{tag}"), &hit_uids)?;
            for (u, mid) in &hit_to_id {
                let Some(e) = env_get(&envs, u) else { continue };
                if out.iter().any(|(k, _)| k == mid) {
                    continue;
                }
                out.push((
                    mid.clone(),
                    EnvelopeLookup {
                        from: e.from.clone(),
                        to: e.to.clone(),
                    },
                ));
            }
        }
        Ok(())
    })();
    conn.close();
    result?;
    Ok(out)
}

/// replace(/[\r\n]+/g, "")
fn strip_crlf_runs(s: &str) -> String {
    s.chars().filter(|c| *c != '\r' && *c != '\n').collect()
}

// Batched Return-Path header fetch; best-effort like snippets. Used to
// spot Google Voice forwards via their stable bounce domain.
fn fetch_return_paths(conn: &mut Conn, tag: &str, uids: &[String]) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let lines = match conn.cmd(
        tag,
        &format!(
            "UID FETCH {} (UID BODY.PEEK[HEADER.FIELDS (RETURN-PATH)])",
            uids.join(",")
        ),
    ) {
        Ok(lines) => lines,
        Err(_) => return out, // optional — From-address detection fallback
    };
    for block in fetch_blocks(&lines) {
        let joined = block.join("\r\n");
        let Some(uid) = uid_in(&joined) else { continue };
        let text = literal_payload(&joined, false);
        if let Some(rp) = return_path_in(&text) {
            map_set(&mut out, uid, rp);
        }
    }
    out
}

/// /^return-path:\s*(\S+)/im
fn return_path_in(text: &str) -> Option<String> {
    let mut pos = 0;
    loop {
        if starts_ci(text, pos, "return-path:") {
            let rest = text[pos + 12..].trim_start_matches(is_js_space);
            let end = rest
                .char_indices()
                .find(|(_, c)| is_js_space(*c))
                .map(|(i, _)| i)
                .unwrap_or(rest.len());
            if end > 0 {
                return Some(rest[..end].to_string());
            }
        }
        match text[pos..].find('\n') {
            Some(rel) => pos += rel + 1,
            None => return None,
        }
        if pos >= text.len() {
            return None;
        }
    }
}

/// List starred (\Flagged) messages in INBOX, newest first.
pub fn fetch_starred(cfg0: &ImapConfig, limit: i64) -> Result<Vec<StarredMail>, ImapError> {
    let mut conn = login(cfg0, "INBOX")?;
    let result = (|| -> Result<Vec<StarredMail>, ImapError> {
        let uids = parse_search_uids(&conn.cmd("a003", "UID SEARCH FLAGGED")?);
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let (from, to) = js_slice_bounds(uids.len(), -limit.min(200), None);
        let picked = &uids[from..to];
        let envs = fetch_envelopes(&mut conn, "a004", picked)?;
        let snips = fetch_snippets(&mut conn, "a005", picked, 280);
        let mut mails: Vec<StarredMail> = picked
            .iter()
            .map(|uid| {
                let e = env_get(&envs, uid);
                StarredMail {
                    uid: uid.clone(),
                    from: e.map(|e| e.from.clone()).unwrap_or_default(),
                    subject: e
                        .map(|e| e.subject.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(no subject)".to_string()),
                    date: e.map(|e| e.date.clone()).unwrap_or_default(),
                    snippet: snips
                        .iter()
                        .find(|(u, _)| u == uid)
                        .map(|(_, s)| s.clone())
                        .unwrap_or_default(),
                }
            })
            .collect();
        mails.reverse(); // newest first
        Ok(mails)
    })();
    conn.close();
    result
}

#[derive(Clone, Debug, Default)]
pub struct UnseenMail {
    pub uid: String,
    pub from: String,
    /// Recipient emails from the envelope to/cc lists.
    pub to: Vec<String>,
    pub subject: String,
    pub date: String,
    /// Full INTERNALDATE as ISO UTC ("" when unparseable).
    pub date_time: String,
    pub snippet: String, // 280-char preview for list views
    pub body: String,    // fuller decoded text (4000 chars) for stored messages
    pub return_path: String,
    pub message_id: String,
}

/// Fetch UNSEEN messages from a mailbox (INBOX by default, oldest
/// first), then mark them \Seen.
pub fn fetch_unseen(
    cfg0: &ImapConfig,
    limit: i64,
    mailbox: &str,
    body_chars: i64,
) -> Result<Vec<UnseenMail>, ImapError> {
    let mut conn = login(cfg0, mailbox)?;
    let result = (|| -> Result<Vec<UnseenMail>, ImapError> {
        let uids = parse_search_uids(&conn.cmd("b001", "UID SEARCH UNSEEN")?);
        if uids.is_empty() {
            return Ok(Vec::new());
        }
        let (from, to) = js_slice_bounds(uids.len(), 0, Some(limit.min(50)));
        let picked = &uids[from..to];
        let envs = fetch_envelopes(&mut conn, "b002", picked)?;
        // One batched fetch sized for stored bodies; the 280-char list
        // preview is just a prefix of it.
        let bodies = fetch_snippets(&mut conn, "b003", picked, body_chars);
        let rps = fetch_return_paths(&mut conn, "b004", picked);
        let lookup = |map: &[(String, String)], uid: &str| {
            map.iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| s.clone())
                .unwrap_or_default()
        };
        let mails: Vec<UnseenMail> = picked
            .iter()
            .map(|uid| {
                let e = env_get(&envs, uid);
                let body = lookup(&bodies, uid);
                UnseenMail {
                    uid: uid.clone(),
                    from: e.map(|e| e.from.clone()).unwrap_or_default(),
                    to: e.map(|e| e.to.clone()).unwrap_or_default(),
                    subject: e
                        .map(|e| e.subject.clone())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(no subject)".to_string()),
                    date: e.map(|e| e.date.clone()).unwrap_or_default(),
                    date_time: e.map(|e| e.date_time.clone()).unwrap_or_default(),
                    snippet: slice_utf16(&body, 280),
                    body,
                    return_path: lookup(&rps, uid),
                    message_id: e.map(|e| e.message_id.clone()).unwrap_or_default(),
                }
            })
            .collect();
        conn.cmd(
            "b005",
            &format!("UID STORE {} +FLAGS (\\Seen)", picked.join(",")),
        )?;
        Ok(mails)
    })();
    conn.close();
    result
}

/// Pull a bare email address out of "Name <addr>" or a raw address.
pub fn extract_email(from: &str) -> String {
    // /<([^<>@\s]+@[^<>\s]+)>/
    let chars: Vec<(usize, char)> = from.char_indices().collect();
    for (idx, (pos, c)) in chars.iter().enumerate() {
        if *c != '<' {
            continue;
        }
        // [^<>@\s]+ @ [^<>\s]+ then >
        let rest = &from[pos + 1..];
        let local_len = rest
            .char_indices()
            .find(|(_, ch)| matches!(ch, '<' | '>' | '@') || is_js_space(*ch))
            .map(|(i, _)| i)
            .unwrap_or(rest.len());
        if local_len == 0 || !rest[local_len..].starts_with('@') {
            continue;
        }
        let domain = &rest[local_len + 1..];
        let domain_len = domain
            .char_indices()
            .find(|(_, ch)| matches!(ch, '<' | '>') || is_js_space(*ch))
            .map(|(i, _)| i)
            .unwrap_or(domain.len());
        if domain_len > 0 && domain[domain_len..].starts_with('>') {
            return lower(&rest[..local_len + 1 + domain_len]);
        }
        let _ = idx;
    }
    // /([^\s<>,;]+@[^\s<>,;]+)/ — the local part may itself contain
    // @ (greedy), so a match is a maximal allowed run that contains
    // an @ with something on both sides.
    let mut i = 0;
    while i < from.len() {
        let rest = &from[i..];
        let run_len = rest
            .char_indices()
            .find(|(_, ch)| is_js_space(*ch) || matches!(ch, '<' | '>' | ',' | ';'))
            .map(|(j, _)| j)
            .unwrap_or(rest.len());
        if run_len > 0 {
            let run = &rest[..run_len];
            let has_split = run
                .char_indices()
                .any(|(j, c)| c == '@' && j > 0 && j + 1 < run.len());
            if has_split {
                return lower(run);
            }
            i += run_len;
        } else {
            i += rest.chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        }
    }
    lower(js_trim(from))
}

// ---------- Google Voice / sender helpers ----------

fn is_skip_sender(email: &str) -> bool {
    // /^(noreply|no-reply|donotreply|mailer-daemon|postmaster)@/i
    [
        "noreply@",
        "no-reply@",
        "donotreply@",
        "mailer-daemon@",
        "postmaster@",
    ]
    .iter()
    .any(|p| starts_ci(email, 0, p))
}

fn is_gv_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("txt.voice.google.com")
        || host.eq_ignore_ascii_case("mms.voice.google.com")
}

fn has_gv_bounce(return_path: &str) -> bool {
    // /@grandcentral\.bounces\.google\.com/i
    find_ci(return_path, "@grandcentral.bounces.google.com", 0).is_some()
}

/// Pull the sender's 10-digit number out of a Google Voice forward
/// address (composite own.sender.token, 11-digit, or 10-digit forms
/// on txt./mms.voice.google.com). "" when not a GV forward.
pub fn parse_gv_number(raw_from: &str) -> String {
    let email = lower(&extract_email(raw_from));
    let Some(at) = email.rfind('@') else {
        return String::new();
    };
    if !is_gv_host(&email[at + 1..]) {
        return String::new();
    }
    let parts: Vec<&str> = email[..at].split('.').collect();
    let num_parts: Vec<&str> = parts
        .iter()
        .copied()
        .filter(|p| (10..=11).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        .collect();
    // In the composite format the first numeric part is the account's
    // own GV number; the sender is the next one.
    let cand = num_parts
        .iter()
        .find(|p| **p != parts[0])
        .or_else(|| num_parts.first())
        .copied()
        .unwrap_or("");
    let digits = if cand.len() == 11 && cand.starts_with('1') {
        &cand[1..]
    } else {
        cand
    };
    if digits.len() == 10 && digits.bytes().all(|b| b.is_ascii_digit()) {
        digits.to_string()
    } else {
        String::new()
    }
}

/// Strip the Google Voice email footer from an inbound SMS body:
/// everything from the "To respond to this text message" line (or the
/// YOUR ACCOUNT block) on is boilerplate, not the message.
pub fn strip_gv_footer(body: &str) -> String {
    // /^\s*<\s*https?:\/\/voice.google.com\s*>\s*/i
    let mut s = body;
    {
        let t = s.trim_start_matches(is_js_space);
        if let Some(after) = strip_voice_link(t) {
            s = after.trim_start_matches(is_js_space);
        }
    }
    // /\s*YOUR ACCOUNT\s*<\s*https?:\/\/voice.google.com\s*>[\s\S]*$/i
    if let Some(cut) = find_account_block(s) {
        s = &s[..cut];
    }
    // /\s*To respond to this text message[\s\S]*$/i
    if let Some(pos) = find_ci(s, "To respond to this text message", 0) {
        s = &s[..pos];
    }
    js_trim(s).to_string()
}

/// `< https?://voice.google.com >` at the start (dots match any char,
/// as in the TS regex); returns the remainder.
fn strip_voice_link(t: &str) -> Option<&str> {
    let t = t.strip_prefix('<')?.trim_start_matches(is_js_space);
    let t = if starts_ci(t, 0, "https://") {
        &t[8..]
    } else if starts_ci(t, 0, "http://") {
        &t[7..]
    } else {
        return None;
    };
    // voice.google.com with unescaped dots
    let pat = "voice.google.com";
    if t.len() < pat.len() {
        return None;
    }
    let head: Vec<char> = t.chars().take(pat.len()).collect();
    if head.len() < pat.len() {
        return None;
    }
    for (i, pc) in pat.chars().enumerate() {
        if pc != '.' && !head[i].eq_ignore_ascii_case(&pc) {
            return None;
        }
    }
    let t = &t[head.iter().map(|c| c.len_utf8()).sum::<usize>()..];
    let t = t.trim_start_matches(is_js_space);
    t.strip_prefix('>')
}

fn find_account_block(s: &str) -> Option<usize> {
    let mut from = 0;
    while let Some(pos) = find_ci(s, "YOUR ACCOUNT", from) {
        let after = s[pos + 12..].trim_start_matches(is_js_space);
        if strip_voice_link(after).is_some() {
            return Some(pos);
        }
        from = pos + 1;
    }
    None
}

/// Drop quoted reply history and signatures from an inbound email
/// body (Gmail/Outlook quote headers, ">" lines, "-- " delimiters).
/// Returns the original when nothing new would remain.
pub fn strip_email_quotes(body: &str) -> String {
    if body.is_empty() {
        return body.to_string();
    }
    let normalized = body.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut end = lines.len();
    for (i, l) in lines.iter().enumerate() {
        if is_gmail_quote_header(l) {
            end = i;
            break;
        }
        if is_original_message_line(l) {
            end = i;
            break;
        }
        if l.len() >= 10 && l.bytes().all(|b| b == b'_') && i > 0 {
            end = i;
            break;
        }
        if *l == "--" || *l == "-- " {
            end = i;
            break;
        }
        if is_from_header_line(l) {
            let mut headers = 0;
            let mut j = i + 1;
            while j < lines.len() && is_outlook_header_line(lines[j]) {
                headers += 1;
                j += 1;
            }
            if headers >= 2 {
                end = i;
                break;
            }
        }
    }
    let mut kept = lines[..end]
        .iter()
        .filter(|l| !is_quoted_line(l))
        .copied()
        .collect::<Vec<_>>()
        .join("\n");
    if end == lines.len() {
        // Jammed / single-line bodies: the Gmail header sits mid-line.
        // Strict weekday form plus a ">" quote marker right after, so
        // a fresh "On Friday, she wrote: ..." is never cut.
        if let Some((start, match_end)) = find_jammed_quote_header(&kept) {
            let window_end = (match_end + 80).min(kept.len());
            let mut we = window_end;
            while we > match_end && !kept.is_char_boundary(we) {
                we -= 1;
            }
            if kept[match_end..we].contains('>') {
                kept = kept[..start].to_string();
            }
        }
    }
    // replace(/\n{3,}/g, "\n\n").trim()
    let mut out = String::new();
    let mut run = 0;
    for c in kept.chars() {
        if c == '\n' {
            run += 1;
            if run <= 2 {
                out.push(c);
            }
        } else {
            run = 0;
            out.push(c);
        }
    }
    let out = js_trim(&out).to_string();
    if out.is_empty() {
        body.to_string()
    } else {
        out
    }
}

/// /^On .+ wrote:$/
fn is_gmail_quote_header(l: &str) -> bool {
    l.starts_with("On ") && l.ends_with(" wrote:") && l.len() > "On  wrote:".len()
}

/// /^-{2,}\s*Original Message\s*-{2,}$/i
fn is_original_message_line(l: &str) -> bool {
    let lead = l.bytes().take_while(|b| *b == b'-').count();
    if lead < 2 {
        return false;
    }
    let rest = l[lead..].trim_start_matches(is_js_space);
    if !starts_ci(rest, 0, "Original Message") {
        return false;
    }
    let rest = rest[16..].trim_start_matches(is_js_space);
    rest.len() >= 2 && rest.bytes().all(|b| b == b'-')
}

/// /^From: \S/
fn is_from_header_line(l: &str) -> bool {
    l.starts_with("From: ")
        && l[6..]
            .chars()
            .next()
            .map(|c| !is_js_space(c))
            .unwrap_or(false)
}

/// /^(Sent|To|Cc|Date|Subject): /i
fn is_outlook_header_line(l: &str) -> bool {
    ["Sent: ", "To: ", "Cc: ", "Date: ", "Subject: "]
        .iter()
        .any(|p| starts_ci(l, 0, p))
}

/// /^\s*>/
fn is_quoted_line(l: &str) -> bool {
    l.trim_start_matches(is_js_space).starts_with('>')
}

/// /\bOn (?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), .*? wrote:/ — returns
/// (match start, match end). `.` does not cross newlines.
fn find_jammed_quote_header(s: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    while let Some(pos) = s[from..].find("On ") {
        let start = from + pos;
        let before_ok = s[..start]
            .chars()
            .next_back()
            .map(|c| !is_js_word(c))
            .unwrap_or(true);
        if before_ok {
            let rest = &s[start + 3..];
            let weekday_ok = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
                .iter()
                .any(|d| rest.starts_with(d) && rest[3..].starts_with(", "));
            if weekday_ok {
                // .*? wrote: within the same line
                let line = rest.split('\n').next().unwrap_or("");
                if let Some(w) = line.find(" wrote:") {
                    return Some((start, start + 3 + w + " wrote:".len()));
                }
            }
        }
        from = start + 1;
    }
    None
}

/// If `raw` is a MIME multipart (or carries part headers), extract
/// the first text/plain part and decode its Content-Transfer-Encoding.
/// None when no text/plain part is present.
pub fn decode_mime_text(raw: &str) -> Option<String> {
    let lines: Vec<&str> = split_crlf_lines(raw);
    let mut i = lines.iter().position(|l| is_content_type_plain(l))?;
    let mut encoding = String::new();
    let mut charset = "utf-8".to_string();
    i += 1;
    while i < lines.len() {
        let l = lines[i];
        if js_trim(l).is_empty() {
            i += 1;
            break; // blank line: part headers end, body begins
        }
        if let Some(enc) = header_value_token(l, "content-transfer-encoding:") {
            encoding = lower(&enc);
        }
        if let Some(cs) = content_type_charset(l) {
            charset = lower(&cs);
        }
        if starts_ci(l, 0, "content-type:") {
            return None; // ran into the next part: malformed
        }
        i += 1;
    }
    let mut body_lines: Vec<&str> = Vec::new();
    while i < lines.len() {
        if lines[i].starts_with("--") {
            break; // MIME boundary
        }
        body_lines.push(lines[i]);
        i += 1;
    }
    let mut text = body_lines.join("\n");
    if encoding == "base64" {
        let stripped: String = text.chars().filter(|c| !is_js_space(*c)).collect();
        let bytes = base64_decode(&stripped);
        text = if charset == "utf-8" || charset == "utf8" {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            latin1(&bytes)
        };
    } else if encoding == "quoted-printable" {
        // A soft break (= at end of line, incl. the last line).
        let with_nl = format!("{text}\n");
        let no_soft = with_nl.replace("=\r\n", "").replace("=\n", "");
        let bytes = qp_bytes(&no_soft);
        text = String::from_utf8_lossy(&bytes).into_owned();
    }
    Some(text)
}

/// split(/\r?\n/)
fn split_crlf_lines(raw: &str) -> Vec<&str> {
    raw.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

/// /^content-type:\s*text\/plain/i
fn is_content_type_plain(l: &str) -> bool {
    if !starts_ci(l, 0, "content-type:") {
        return false;
    }
    let rest = l[13..].trim_start_matches(is_js_space);
    starts_ci(rest, 0, "text/plain")
}

/// /^<name>\s*([^\s;]+)/i — first token of a header value.
fn header_value_token(l: &str, name: &str) -> Option<String> {
    if !starts_ci(l, 0, name) {
        return None;
    }
    let rest = l[name.len()..].trim_start_matches(is_js_space);
    let end = rest
        .char_indices()
        .find(|(_, c)| is_js_space(*c) || *c == ';')
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    if end == 0 {
        None
    } else {
        Some(rest[..end].to_string())
    }
}

/// /^content-type:[^;]*;\s*charset="?([^"\s;]+)"?/i
fn content_type_charset(l: &str) -> Option<String> {
    if !starts_ci(l, 0, "content-type:") {
        return None;
    }
    let rest = &l[13..];
    let semi = rest.find(';')?;
    // [^;]* cannot cross the first ;, so charset must follow it.
    let after = rest[semi + 1..].trim_start_matches(is_js_space);
    if !starts_ci(after, 0, "charset=") {
        return None;
    }
    let mut v = &after[8..];
    if let Some(stripped) = v.strip_prefix('"') {
        v = stripped;
    }
    let end = v
        .char_indices()
        .find(|(_, c)| *c == '"' || *c == ';' || is_js_space(*c))
        .map(|(i, _)| i)
        .unwrap_or(v.len());
    if end == 0 {
        None
    } else {
        Some(v[..end].to_string())
    }
}

/// Quoted-printable to bytes: =XX hex, anything else its low byte.
fn qp_bytes(s: &str) -> Vec<u8> {
    let chars: Vec<char> = s.chars().collect();
    let mut bytes = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '='
            && i + 2 < chars.len()
            && chars[i + 1].is_ascii_hexdigit()
            && chars[i + 2].is_ascii_hexdigit()
        {
            let hex: String = chars[i + 1..i + 3].iter().collect();
            bytes.push(u8::from_str_radix(&hex, 16).unwrap_or(0));
            i += 3;
        } else {
            bytes.push((chars[i] as u32 & 0xff) as u8);
            i += 1;
        }
    }
    bytes
}

/// "New text message from Acela (513) 967-2841" -> "5139672841".
fn subject_phone(subject: &str) -> String {
    // /\((\d{3})\)\s*(\d{3})[.-]?(\d{4})/
    let b = subject.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'('
            && i + 5 < b.len()
            && b[i + 1..i + 4].iter().all(|c| c.is_ascii_digit())
            && b[i + 4] == b')'
        {
            let rest = subject[i + 5..].trim_start_matches(is_js_space);
            let rb = rest.as_bytes();
            if rb.len() >= 7 && rb[..3].iter().all(|c| c.is_ascii_digit()) {
                let mut j = 3;
                if j < rb.len() && (rb[j] == b'.' || rb[j] == b'-') {
                    j += 1;
                }
                if rb.len() >= j + 4 && rb[j..j + 4].iter().all(|c| c.is_ascii_digit()) {
                    return format!(
                        "{}{}{}",
                        &subject[i + 1..i + 4],
                        &rest[..3],
                        &rest[j..j + 4]
                    );
                }
            }
        }
        i += 1;
    }
    String::new()
}

/// Resolve the sender's 10-digit number for a Google Voice message:
/// From address first, then the GV bounce domain in Return-Path with
/// the number from the subject line.
pub fn gv_number_from(from: &str, subject: &str, return_path: &str) -> String {
    let n = parse_gv_number(from);
    if !n.is_empty() {
        return n;
    }
    if has_gv_bounce(return_path) {
        subject_phone(subject)
    } else {
        String::new()
    }
}

#[derive(Clone, Debug)]
pub struct MissedCall {
    pub name: String,
    pub digits: String,
}

/// Google Voice missed-call notification (voice-noreply@google.com,
/// "New missed call from <Name>.", body "You missed a call from
/// <Name> (<phone>)."). None when the mail isn't one.
pub fn parse_missed_call(from: &str, subject: &str, body: &str) -> Option<MissedCall> {
    if !lower(from).contains("voice-noreply@google.com") {
        return None;
    }
    // /^new missed call from\b/i
    if !starts_ci(subject, 0, "new missed call from") {
        return None;
    }
    if subject[20..]
        .chars()
        .next()
        .map(is_js_word)
        .unwrap_or(false)
    {
        return None;
    }
    // /you missed a call from\s+(.+?)\s*\(?(\d{3})\)?[.\s-]*(\d{3})[.\s-]*(\d{4})/i
    let mut from_pos = 0;
    while let Some(pos) = find_ci(body, "you missed a call from", from_pos) {
        let after = &body[pos + 22..];
        if after.chars().next().map(is_js_space).unwrap_or(false) {
            let rest = after.trim_start_matches(is_js_space);
            if let Some((name, digits)) = match_missed_call_tail(rest) {
                let digits: String = digits.chars().filter(|c| c.is_ascii_digit()).collect();
                if digits.len() != 10 {
                    return None;
                }
                let name = js_trim(&name)
                    .trim_matches(|c| matches!(c, '"' | '\'' | '\u{201c}' | '\u{201d}'))
                    .to_string();
                return Some(MissedCall {
                    name: if name.is_empty() {
                        "Unknown".to_string()
                    } else {
                        name
                    },
                    digits,
                });
            }
        }
        from_pos = pos + 1;
    }
    None
}

/// `(.+?)\s*\(?(\d{3})\)?[.\s-]*(\d{3})[.\s-]*(\d{4})` at the start;
/// name is lazy and cannot cross a newline. Returns (name, digits).
fn match_missed_call_tail(s: &str) -> Option<(String, String)> {
    let line_end = s.find('\n').unwrap_or(s.len());
    // Try name end positions from shortest to longest (lazy .+?).
    let mut name_end = 1;
    while name_end <= line_end {
        if !s.is_char_boundary(name_end) {
            name_end += 1;
            continue;
        }
        let name = &s[..name_end];
        let rest = s[name_end..].trim_start_matches(is_js_space);
        if let Some(digits) = match_phone_tail(rest) {
            return Some((name.to_string(), digits));
        }
        name_end += 1;
    }
    None
}

/// `\(?(\d{3})\)?[.\s-]*(\d{3})[.\s-]*(\d{4})` at the start.
fn match_phone_tail(s: &str) -> Option<String> {
    let mut rest = s.strip_prefix('(').unwrap_or(s);
    fn take3<'a>(r: &'a str) -> Option<(&'a str, &'a str)> {
        if r.len() >= 3 && r.as_bytes()[..3].iter().all(|b| b.is_ascii_digit()) {
            Some((&r[..3], &r[3..]))
        } else {
            None
        }
    }
    let (a, r) = take3(rest)?;
    rest = r.strip_prefix(')').unwrap_or(r);
    rest = rest.trim_start_matches(|c: char| c == '.' || c == '-' || is_js_space(c));
    let (b, r) = take3(rest)?;
    rest = r.trim_start_matches(|c: char| c == '.' || c == '-' || is_js_space(c));
    if rest.len() >= 4 && rest.as_bytes()[..4].iter().all(|b| b.is_ascii_digit()) {
        Some(format!("{a}{b}{}", &rest[..4]))
    } else {
        None
    }
}

/// Display name from an addrText: `"Acela (SMS)" <...>` or `Acela (SMS) <...>`.
fn display_name_of(addr_text: &str) -> String {
    let t = js_trim(addr_text);
    // /^\s*"([^"]*)"\s*</ then /^\s*([^<]*?)\s*</
    if let Some(quoted) = t.strip_prefix('"') {
        if let Some(close) = quoted.find('"') {
            if js_trim(&quoted[close + 1..]).starts_with('<') {
                return js_trim(&quoted[..close]).to_string();
            }
        }
    }
    match t.find('<') {
        Some(pos) => js_trim(&t[..pos]).to_string(),
        None => String::new(),
    }
}

/// Clean a GV sender name: drop the " (SMS)" tag; reject blanks and
/// phone-like strings.
fn clean_gv_name(n: &str) -> String {
    // replace(/\s*\(SMS\)\s*$/i, "")
    let mut c = n;
    let mut from = 0;
    while let Some(pos) = find_ci(c, "(SMS)", from) {
        if js_trim(&c[pos + 5..]).is_empty() {
            c = js_trim(&c[..pos]);
            break;
        }
        from = pos + 1;
    }
    let c = js_trim(c);
    if c.is_empty()
        || c.chars().all(|ch| {
            ch.is_ascii_digit() || is_js_space(ch) || matches!(ch, '(' | ')' | '+' | '.' | '-')
        })
    {
        return String::new();
    }
    c.to_string()
}

/// "New text message from Acela (513) 967-2841" -> "Acela".
fn subject_gv_name(subject: &str) -> String {
    // /\bfrom\s+(.+?)\s+\(\d{3}\)/i
    let mut from_pos = 0;
    while let Some(pos) = find_ci(subject, "from", from_pos) {
        let before_ok = subject[..pos]
            .chars()
            .next_back()
            .map(|c| !is_js_word(c))
            .unwrap_or(true);
        let after = &subject[pos + 4..];
        if before_ok && after.chars().next().map(is_js_space).unwrap_or(false) {
            let rest = after.trim_start_matches(is_js_space);
            // lazy .+? then \s+\(\d{3}\)
            let mut end = 1;
            while end <= rest.len() {
                if rest.is_char_boundary(end) && !rest[..end].contains('\n') {
                    let tail = &rest[end..];
                    if tail.chars().next().map(is_js_space).unwrap_or(false) {
                        let tail = tail.trim_start_matches(is_js_space);
                        let tb = tail.as_bytes();
                        if tb.len() >= 5
                            && tb[0] == b'('
                            && tb[1..4].iter().all(|b| b.is_ascii_digit())
                            && tb[4] == b')'
                        {
                            return clean_gv_name(&rest[..end]);
                        }
                    }
                }
                end += 1;
            }
        }
        from_pos = pos + 1;
    }
    String::new()
}

/// Best sender name for a GV forward: display name, then subject.
fn gv_sender_name(from: &str, subject: &str) -> String {
    let n = clean_gv_name(&display_name_of(from));
    if !n.is_empty() {
        n
    } else {
        subject_gv_name(subject)
    }
}

// ---------- sent-folder / SMS harvesting ----------

#[derive(Clone, Debug)]
pub struct HarvestedContact {
    pub name: String,
    pub email: String,
    pub count: i64,
}

#[derive(Clone, Debug)]
pub struct GvReplyTo {
    pub message_id: String,
    pub from: String,
    pub subject: String,
}

#[derive(Clone, Debug)]
pub struct HarvestedSms {
    pub number: String, // 10 digits
    pub name: String,
    pub count: i64,
    pub last_date: String, // YYYY-MM-DD
    pub reply_to: Option<GvReplyTo>,
}

#[derive(Clone, Debug)]
pub struct SmsHarvest {
    pub conversations: Vec<HarvestedSms>,
    pub scanned: i64,
}

/// IMAP SEARCH SINCE date (local calendar day, `days` ago).
fn since_date(days: i64) -> String {
    let ms = now_millis() - days * 86_400_000;
    let (y, mo, d, ..) = local_zone().local_parts(ms);
    format!("{:02}-{}-{}", d, MONTH_NAMES[(mo - 1) as usize], y)
}

/// Most-recent Google Voice SMS conversations in INBOX over the last
/// `days`. Read-only: ENVELOPE fetches never set \Seen.
pub fn harvest_recent_sms(cfg0: &ImapConfig, days: i64) -> Result<SmsHarvest, ImapError> {
    let mut conn = login(cfg0, "INBOX")?;
    let result = (|| -> Result<SmsHarvest, ImapError> {
        let uids = parse_search_uids(
            &conn.cmd("s001", &format!("UID SEARCH SINCE {}", since_date(days)))?,
        );
        if uids.is_empty() {
            return Ok(SmsHarvest {
                conversations: Vec::new(),
                scanned: 0,
            });
        }
        let (from, to) = js_slice_bounds(uids.len(), -500, None);
        let picked = &uids[from..to];
        let envs = fetch_envelopes(&mut conn, "s002", picked)?;
        let rps = fetch_return_paths(&mut conn, "s003", picked);
        // number -> (name, count, last, reply_to), insertion ordered
        let mut agg: Vec<(String, String, i64, String, Option<GvReplyTo>)> = Vec::new();
        for uid in picked {
            let Some(e) = env_get(&envs, uid) else {
                continue;
            };
            let rp = rps
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| s.as_str())
                .unwrap_or("");
            let num = gv_number_from(&e.from, &e.subject, rp);
            if num.is_empty() {
                continue;
            }
            let nm = gv_sender_name(&e.from, &e.subject);
            let reply_to = if e.message_id.is_empty() {
                None
            } else {
                Some(GvReplyTo {
                    message_id: e.message_id.clone(),
                    from: e.from.clone(),
                    subject: e.subject.clone(),
                })
            };
            if let Some(cur) = agg.iter_mut().find(|(n, ..)| *n == num) {
                if !nm.is_empty() && e.date >= cur.3 {
                    cur.1 = nm;
                }
                cur.2 += 1;
                if e.date > cur.3 {
                    cur.3 = e.date.clone();
                    if reply_to.is_some() {
                        cur.4 = reply_to;
                    }
                }
            } else {
                agg.push((num, nm, 1, e.date.clone(), reply_to));
            }
        }
        let mut conversations: Vec<HarvestedSms> = agg
            .into_iter()
            .map(|(number, name, count, last_date, reply_to)| HarvestedSms {
                number,
                name,
                count,
                last_date,
                reply_to,
            })
            .collect();
        conversations.sort_by(|a, b| {
            b.last_date
                .cmp(&a.last_date)
                .then_with(|| b.count.cmp(&a.count))
        });
        Ok(SmsHarvest {
            conversations,
            scanned: picked.len() as i64,
        })
    })();
    conn.close();
    result
}

#[derive(Clone, Debug)]
pub struct GvThreadHead {
    pub message_id: String,
    pub from: String,
    pub subject: String,
}

/// Newest Google Voice forward for one 10-digit number in the last
/// `days`. Read-only. Used at SMS send time so the outbound message
/// is always a reply to the previous thread.
pub fn latest_gv_forward(
    cfg0: &ImapConfig,
    digits: &str,
    days: i64,
) -> Result<Option<GvThreadHead>, ImapError> {
    if digits.len() != 10 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Ok(None);
    }
    let mut conn = login(cfg0, "INBOX")?;
    let result = (|| -> Result<Option<GvThreadHead>, ImapError> {
        let uids = parse_search_uids(
            &conn.cmd("t001", &format!("UID SEARCH SINCE {}", since_date(days)))?,
        );
        if uids.is_empty() {
            return Ok(None);
        }
        let (from, to) = js_slice_bounds(uids.len(), -500, None);
        let picked = &uids[from..to];
        let envs = fetch_envelopes(&mut conn, "t002", picked)?;
        let rps = fetch_return_paths(&mut conn, "t003", picked);
        let mut best: Option<GvThreadHead> = None;
        let mut best_date = String::new();
        for uid in picked {
            let Some(e) = env_get(&envs, uid) else {
                continue;
            };
            if e.message_id.is_empty() || e.from.is_empty() {
                continue;
            }
            let rp = rps
                .iter()
                .find(|(u, _)| u == uid)
                .map(|(_, s)| s.as_str())
                .unwrap_or("");
            if gv_number_from(&e.from, &e.subject, rp) != digits {
                continue;
            }
            if best.is_none() || e.date >= best_date {
                best = Some(GvThreadHead {
                    message_id: e.message_id.clone(),
                    from: e.from.clone(),
                    subject: e.subject.clone(),
                });
                best_date = e.date.clone();
            }
        }
        Ok(best)
    })();
    conn.close();
    result
}

/// Find the sent mailbox: "Sent", "[Gmail]/Sent Mail", "Sent Items", …
fn find_sent_mailbox(conn: &mut Conn) -> Result<Option<String>, ImapError> {
    let lines = conn.cmd("h002", "LIST \"\" \"*\"")?;
    let mut names: Vec<String> = Vec::new();
    for line in &lines {
        // replace(/^\* LIST\s+/i, ""); unchanged lines are skipped
        if !starts_ci(line, 0, "* LIST") {
            continue;
        }
        let after = &line[6..];
        if !after.chars().next().map(is_js_space).unwrap_or(false) {
            continue;
        }
        let mut rest = after.trim_start_matches(is_js_space).to_string();
        // Response shape: (flags) delimiter name
        let mut parts: Vec<ImapValue> = Vec::new();
        for _ in 0..3 {
            if js_trim(&rest).is_empty() {
                break;
            }
            let (v, r) = parse_imap_value(&rest);
            parts.push(v);
            rest = r;
        }
        if let Some(ImapValue::Str(name)) = parts.get(2) {
            names.push(name.clone());
        }
    }
    let tests: [fn(&str) -> bool; 4] = [
        |n| n.eq_ignore_ascii_case("sent"),
        |n| n.eq_ignore_ascii_case("[gmail]/sent mail"),
        |n| {
            lower(n).starts_with("sent ")
                && (lower(n) == "sent items" || lower(n) == "sent messages")
        },
        |n| find_ci(n, "sent", 0).is_some(),
    ];
    for test in tests {
        if let Some(hit) = names.iter().find(|n| test(n)) {
            return Ok(Some(hit.clone()));
        }
    }
    Ok(None)
}

/// (name, email) pairs from the envelope to/cc lists.
fn envelope_addrs(env: &[ImapValue]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for idx in [5usize, 6] {
        // to, cc
        let Some(list) = env.get(idx).and_then(|v| v.as_list()) else {
            continue;
        };
        for a in list {
            let Some(items) = a.as_list() else { continue };
            let get = |i: usize| items.get(i).cloned().unwrap_or(ImapValue::Null);
            let (raw_name, mailbox, host) = (get(0), get(2), get(3));
            let email = if mailbox.truthy() && host.truthy() {
                lower(&format!("{}@{}", mailbox.js_string(), host.js_string()))
            } else {
                String::new()
            };
            if email.is_empty() || !email.contains('@') {
                continue;
            }
            let raw = if raw_name.truthy() {
                raw_name.js_string()
            } else {
                String::new()
            };
            let name = js_trim(&decode_header(&raw)).to_string();
            out.push((name, email));
        }
    }
    out
}

/// Scan the last `limit` messages in the sent folder and aggregate
/// the recipients into contacts, most-emailed first.
pub fn harvest_sent_contacts(
    cfg0: &ImapConfig,
    limit: i64,
    self_emails: &[String],
) -> Result<Vec<HarvestedContact>, ImapError> {
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| -> Result<Vec<HarvestedContact>, ImapError> {
        let sent = find_sent_mailbox(&mut conn)?;
        let Some(sent) = sent else {
            return ierr(502, "couldn't find a Sent folder in this mailbox");
        };
        let sel = conn.cmd("h003", &format!("EXAMINE {}", qstr(&sent)))?;
        let exists = sel.iter().find_map(|l| parse_exists(l)).unwrap_or(0);
        if exists == 0 {
            return Ok(Vec::new());
        }
        let start = (exists - limit.min(200) + 1).max(1);
        let lines = conn.cmd("h004", &format!("FETCH {start}:{exists} (ENVELOPE)"))?;
        let self_set: Vec<String> = self_emails
            .iter()
            .map(|s| lower(js_trim(s)))
            .filter(|s| !s.is_empty())
            .collect();
        // email -> (name, count, order)
        let mut agg: Vec<(String, String, i64, i64)> = Vec::new();
        let mut order = 0i64;
        let mut blocks: Vec<String> = Vec::new();
        for line in &lines {
            if is_fetch_line(line) {
                blocks.push(line.clone());
            } else if let Some(last) = blocks.last_mut() {
                last.push_str("\r\n");
                last.push_str(line);
            }
        }
        // Newest first so the first name seen is the freshest.
        for block in blocks.iter().rev() {
            let Some(pos) = find_ci(block, "ENVELOPE", 0) else {
                continue;
            };
            let mut rest = js_trim(&block[pos + 8..]).to_string();
            // /^\{(\d+)\}\n?/
            if rest.starts_with('{') {
                if let Some(close) = rest.find('}') {
                    let digits = &rest[1..close];
                    if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
                        rest = rest[close + 1..]
                            .strip_prefix('\n')
                            .unwrap_or(&rest[close + 1..])
                            .to_string();
                    }
                }
            }
            let (env, _) = parse_imap_value(&rest);
            let Some(items) = env.as_list().map(|l| l.to_vec()) else {
                continue;
            };
            for (name, email) in envelope_addrs(&items) {
                if self_set.contains(&email) || is_skip_sender(&email) {
                    continue;
                }
                if !parse_gv_number(&email).is_empty() {
                    continue; // phone numbers live in the SMS tab
                }
                if let Some(cur) = agg.iter_mut().find(|(e, ..)| *e == email) {
                    cur.2 += 1;
                } else {
                    agg.push((email, name, 1, order));
                    order += 1;
                }
            }
        }
        agg.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.3.cmp(&b.3)));
        Ok(agg
            .into_iter()
            .map(|(email, name, count, _)| HarvestedContact {
                name: if name.is_empty() { email.clone() } else { name },
                email,
                count,
            })
            .collect())
    })();
    conn.close();
    result
}

/// /^\* (\d+) EXISTS/i
fn parse_exists(line: &str) -> Option<i64> {
    let rest = line.strip_prefix("* ")?;
    let ndig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if ndig == 0 || !starts_ci(rest, ndig, " EXISTS") {
        return None;
    }
    rest[..ndig].parse().ok()
}

#[derive(Clone, Debug)]
pub struct SentMailItem {
    pub uid: String,
    pub to: Vec<String>,
    pub subject: String,
    /// ISO timestamp from INTERNALDATE (falls back to envelope date).
    pub date: String,
    pub date_time: String,
    pub message_id: String,
    /// Plain-text snippet, up to 4000 chars.
    pub body: String,
}

#[derive(Clone, Debug)]
pub struct SentMailResult {
    pub mailbox: Option<String>,
    pub items: Vec<SentMailItem>,
    pub max_uid: Option<i64>,
}

/// List sent mail newer than `last_uid` (UID watermark), or — on the
/// first run — everything since `backfill_days` ago. Read-only:
/// EXAMINE never sets flags.
pub fn fetch_sent_mail(
    cfg0: &ImapConfig,
    last_uid: Option<i64>,
    backfill_days: i64,
    max: i64,
) -> Result<SentMailResult, ImapError> {
    let max = max.min(500);
    let (mut conn, _) = connect_and_login(cfg0)?;
    let result = (|| -> Result<SentMailResult, ImapError> {
        let sent = find_sent_mailbox(&mut conn)?;
        let Some(sent) = sent else {
            return Ok(SentMailResult {
                mailbox: None,
                items: Vec::new(),
                max_uid: None,
            });
        };
        conn.cmd("s001", &format!("EXAMINE {}", qstr(&sent)))?;
        let uids = match last_uid {
            Some(last) => {
                parse_search_uids(&conn.cmd("s002", &format!("UID SEARCH UID {}:*", last + 1))?)
            }
            None => parse_search_uids(&conn.cmd(
                "s002",
                &format!("UID SEARCH SINCE {}", since_date(backfill_days)),
            )?),
        };
        if uids.is_empty() {
            return Ok(SentMailResult {
                mailbox: Some(sent),
                items: Vec::new(),
                max_uid: last_uid,
            });
        }
        let max_uid = uids.iter().filter_map(|u| u.parse::<i64>().ok()).max();
        let (from, to) = js_slice_bounds(uids.len(), -max, None);
        let picked = &uids[from..to];
        let envs = fetch_envelopes(&mut conn, "s003", picked)?;
        let bodies = fetch_snippets(&mut conn, "s004", picked, 4000);
        let mut items = Vec::new();
        for uid in picked {
            let Some(e) = env_get(&envs, uid) else {
                continue;
            };
            items.push(SentMailItem {
                uid: uid.clone(),
                to: e.to.clone(),
                subject: if e.subject.is_empty() {
                    "(no subject)".to_string()
                } else {
                    e.subject.clone()
                },
                date: if e.date_time.is_empty() {
                    e.date.clone()
                } else {
                    e.date_time.clone()
                },
                date_time: e.date_time.clone(),
                message_id: e.message_id.clone(),
                body: bodies
                    .iter()
                    .find(|(u, _)| u == uid)
                    .map(|(_, s)| s.clone())
                    .unwrap_or_default(),
            });
        }
        Ok(SentMailResult {
            mailbox: Some(sent),
            items,
            max_uid,
        })
    })();
    conn.close();
    result
}

// ---------- inbound attachment extraction ----------

#[derive(Clone, Debug)]
pub struct InboundAttachment {
    pub filename: String,
    pub mime: String,
    /// Raw file bytes.
    pub data: Vec<u8>,
}

/// Don't fetch full bodies over this size (mirrors the 25 MB send
/// limit, with headroom).
pub const INBOUND_FETCH_MAX: i64 = 30 * 1024 * 1024;
/// Per-file cap for inbound attachments, matching the outbound limit.
pub const INBOUND_FILE_MAX: usize = 25 * 1024 * 1024;
/// Max attachments kept per inbound message, matching the outbound limit.
pub const INBOUND_FILES_PER_MESSAGE: usize = 10;

fn split_head_body(raw: &str) -> (String, String) {
    // /\r?\n\r?\n/ first match
    let b = raw.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\n' {
            let mut j = i + 1;
            if j < b.len() && b[j] == b'\r' {
                j += 1;
            }
            if j < b.len() && b[j] == b'\n' {
                return (raw[..i].to_string(), raw[j + 1..].to_string());
            }
        }
        i += 1;
    }
    (raw.to_string(), String::new())
}

/// Unfold continuation lines; keys lowercased. Repeated headers are
/// joined. Insertion-ordered pairs.
fn header_map(head: &str) -> Vec<(String, String)> {
    let mut map: Vec<(String, String)> = Vec::new();
    let mut cur = String::new();
    for line in split_crlf_lines(head) {
        if (line.starts_with(' ') || line.starts_with('\t')) && !cur.is_empty() {
            if let Some(slot) = map.iter_mut().find(|(k, _)| *k == cur) {
                slot.1.push(' ');
                slot.1.push_str(js_trim(line));
            }
            continue;
        }
        // /^([^:]+):\s*([\s\S]*)$/
        if let Some(colon) = line.find(':') {
            if colon > 0 {
                cur = lower(&line[..colon]);
                let value = js_trim(line[colon + 1..].trim_start_matches(is_js_space));
                if let Some(slot) = map.iter_mut().find(|(k, _)| *k == cur) {
                    slot.1.push(' ');
                    slot.1.push_str(value);
                } else {
                    map.push((cur.clone(), value.to_string()));
                }
            }
        }
    }
    map
}

fn header_get<'a>(map: &'a [(String, String)], key: &str) -> Option<&'a str> {
    map.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// Parse `;`-separated header params, honoring quoted strings. Keys
/// lowercased, insertion-ordered.
fn parse_params(value: &str) -> Vec<(String, String)> {
    let mut params: Vec<(String, String)> = Vec::new();
    let Some(sc) = value.find(';') else {
        return params;
    };
    let mut rest = &value[sc + 1..];
    loop {
        // rest.replace(/^\s*;?\s*/, "")
        rest = rest.trim_start_matches(is_js_space);
        if let Some(stripped) = rest.strip_prefix(';') {
            rest = stripped.trim_start_matches(is_js_space);
        }
        if rest.is_empty() {
            break;
        }
        // /^([^*=\s;]+(?:\*\d+\*?)?\*?)\s*=\s*/
        let Some((name, after_name)) = match_param_name(rest) else {
            break;
        };
        let name = lower(&name);
        rest = after_name;
        let val: String;
        if let Some(quoted) = rest.strip_prefix('"') {
            let mut acc = String::new();
            let mut it = quoted.char_indices();
            let mut consumed = quoted.len();
            while let Some((i, ch)) = it.next() {
                if ch == '\\' {
                    if let Some((_, next)) = it.next() {
                        acc.push(next);
                        continue;
                    }
                    break;
                }
                if ch == '"' {
                    consumed = i + 1;
                    break;
                }
                acc.push(ch);
            }
            val = acc;
            rest = &quoted[consumed..];
        } else {
            let vm_end = rest.find(';').unwrap_or(rest.len());
            val = js_trim(&rest[..vm_end]).to_string();
            // The TS advances by the trimmed length only, leaving any
            // trailing spaces for the next loop's strip.
            rest = &rest[val.len().min(rest.len())..];
        }
        map_set(&mut params, name, val);
    }
    params
}

/// Match a param name plus `\s*=\s*`; returns (name, remainder).
fn match_param_name(rest: &str) -> Option<(String, &str)> {
    // [^*=\s;]+
    let base_len = rest
        .char_indices()
        .find(|(_, c)| *c == '*' || *c == '=' || *c == ';' || is_js_space(*c))
        .map(|(i, _)| i)
        .unwrap_or(rest.len());
    if base_len == 0 {
        return None;
    }
    // Candidate name lengths, longest first (regex greedy + backtrack):
    // base + optional (*digits*?) + optional *
    let mut candidates: Vec<usize> = Vec::new();
    let after_base = &rest[base_len..];
    if let Some(star) = after_base.strip_prefix('*') {
        let ndig = star.bytes().take_while(|b| b.is_ascii_digit()).count();
        if ndig > 0 {
            let mut len = base_len + 1 + ndig;
            if star[ndig..].starts_with('*') {
                if star[ndig + 1..].starts_with('*') {
                    candidates.push(len + 2);
                }
                candidates.push(len + 1);
            }
            candidates.push(len);
            len += 0;
            let _ = len;
        }
        candidates.push(base_len + 1);
    }
    candidates.push(base_len);
    for len in candidates {
        let after = rest[len..].trim_start_matches(is_js_space);
        if let Some(after_eq) = after.strip_prefix('=') {
            return Some((
                rest[..len].to_string(),
                after_eq.trim_start_matches(is_js_space),
            ));
        }
    }
    None
}

fn param_get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn decode_rfc2231(v: &str) -> String {
    // /^([^']*)'[^']*'(.*)$/s
    let (charset, enc) = match v.find('\'') {
        Some(first) => match v[first + 1..].find('\'') {
            Some(second_rel) => {
                let cs = &v[..first];
                (
                    if cs.is_empty() {
                        "utf-8".to_string()
                    } else {
                        lower(cs)
                    },
                    &v[first + 1 + second_rel + 1..],
                )
            }
            None => ("utf-8".to_string(), v),
        },
        None => ("utf-8".to_string(), v),
    };
    let chars: Vec<char> = enc.chars().collect();
    let mut bytes: Vec<u8> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '%'
            && i + 2 < chars.len()
            && chars[i + 1].is_ascii_hexdigit()
            && chars[i + 2].is_ascii_hexdigit()
        {
            let hex: String = chars[i + 1..i + 3].iter().collect();
            bytes.push(u8::from_str_radix(&hex, 16).unwrap_or(0));
            i += 3;
        } else {
            bytes.push((chars[i] as u32 & 0xff) as u8);
            i += 1;
        }
    }
    decode_charset(&charset, &bytes).unwrap_or_else(|_| latin1(&bytes))
}

/// RFC 2231 continuations: filename*0*, filename*1*, ... (or plain
/// numbered).
fn continuation_value(params: &[(String, String)], base: &str) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    for i in 0.. {
        if let Some(v) = param_get(params, &format!("{base}*{i}*")) {
            parts.push(v.to_string());
            continue;
        }
        if let Some(v) = param_get(params, &format!("{base}*{i}")) {
            parts.push(v.to_string());
            continue;
        }
        break;
    }
    if parts.is_empty() {
        None
    } else {
        Some(decode_rfc2231(&parts.join("")))
    }
}

fn strip_quotes(v: &str) -> String {
    // replace(/^"(.*)"$/s, "$1")
    if v.len() >= 2 && v.starts_with('"') && v.ends_with('"') {
        v[1..v.len() - 1].to_string()
    } else {
        v.to_string()
    }
}

/// Best-effort filename from Content-Disposition, falling back to
/// Content-Type name. A present-but-empty value wins (?? semantics).
fn attachment_filename(disp: &str, ctype: &str) -> String {
    let dp = parse_params(disp);
    let cp = parse_params(ctype);
    if let Some(v) = continuation_value(&dp, "filename") {
        return v;
    }
    if let Some(v) = param_get(&dp, "filename*") {
        return decode_rfc2231(v);
    }
    if let Some(v) = param_get(&dp, "filename") {
        return decode_header(&strip_quotes(v));
    }
    if let Some(v) = continuation_value(&cp, "name") {
        return v;
    }
    if let Some(v) = param_get(&cp, "name*") {
        return decode_rfc2231(v);
    }
    if let Some(v) = param_get(&cp, "name") {
        return decode_header(&strip_quotes(v));
    }
    String::new()
}

fn decode_quoted_printable(s: &str) -> Vec<u8> {
    // A trailing "=" is a soft break whose CRLF was consumed by part
    // splitting (a literal "=" is always =3D-encoded).
    let no_soft = s.replace("=\r\n", "").replace("=\n", "");
    let no_soft = no_soft.strip_suffix('=').unwrap_or(&no_soft);
    qp_bytes(no_soft)
}

fn decode_part_body(body: &str, encoding: &str) -> Vec<u8> {
    let enc = lower(if encoding.is_empty() {
        "7bit"
    } else {
        encoding
    });
    if enc == "base64" {
        let stripped: String = body.chars().filter(|c| !is_js_space(*c)).collect();
        return base64_decode(&stripped);
    }
    if enc == "quoted-printable" {
        return decode_quoted_printable(body);
    }
    body.chars().map(|c| (c as u32 & 0xff) as u8).collect()
}

fn split_multipart(body: &str, boundary: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let delim = format!("--{boundary}");
    let mut cur: Option<Vec<&str>> = None;
    for raw_line in split_crlf_lines(body) {
        let line = raw_line.trim_end_matches(is_js_space);
        if line == delim {
            if let Some(done) = cur.take() {
                parts.push(done.join("\r\n"));
            }
            cur = Some(Vec::new());
        } else if line == format!("{delim}--") {
            if let Some(done) = cur.take() {
                parts.push(done.join("\r\n"));
            }
            break;
        } else if let Some(cur) = cur.as_mut() {
            cur.push(raw_line);
        }
    }
    parts
}

fn walk_part(raw: &str, out: &mut Vec<InboundAttachment>, depth: usize) {
    if depth > 8 {
        return;
    }
    let (head, body) = split_head_body(raw);
    let h = header_map(&head);
    let ctype = header_get(&h, "content-type")
        .filter(|v| !v.is_empty())
        .unwrap_or("text/plain")
        .to_string();
    let mime = {
        let m = lower(js_trim(ctype.split(';').next().unwrap_or("")));
        if m.is_empty() {
            "application/octet-stream".to_string()
        } else {
            m
        }
    };
    if mime.starts_with("multipart/") {
        let params = parse_params(&ctype);
        let Some(boundary) = param_get(&params, "boundary").filter(|b| !b.is_empty()) else {
            return;
        };
        let boundary = strip_quotes(boundary);
        for part in split_multipart(&body, &boundary) {
            walk_part(&part, out, depth + 1);
        }
        return;
    }
    let filename = js_trim(&attachment_filename(
        header_get(&h, "content-disposition").unwrap_or(""),
        &ctype,
    ))
    .to_string();
    if filename.is_empty() {
        return;
    }
    let data = decode_part_body(
        &body,
        header_get(&h, "content-transfer-encoding").unwrap_or(""),
    );
    if data.is_empty() {
        return;
    }
    out.push(InboundAttachment {
        filename: slice_utf16(&filename, 120),
        mime: slice_utf16(&mime, 120),
        data,
    });
}

/// Extract file attachments from a raw RFC 5322 message. Only parts
/// carrying a filename are returned. Pure — no network.
pub fn parse_mail_attachments(raw: &str) -> Vec<InboundAttachment> {
    let mut out = Vec::new();
    walk_part(raw, &mut out, 0);
    out
}

/// Pull the literal payload out of a `BODY[] {N}` FETCH response.
fn extract_literal(lines: &[String]) -> String {
    for line in lines {
        // /FETCH[\s\S]*?\{(\d+)\}\n([\s\S]*)$/i
        if let Some(pos) = find_ci(line, "FETCH", 0) {
            let after = &line[pos + 5..];
            if let Some(payload) = literal_payload_opt(after, false) {
                return payload;
            }
        }
    }
    String::new()
}

/// Fetch attachments for the given UIDs in `mailbox` (one connection).
/// Messages over INBOUND_FETCH_MAX are skipped; per message at most
/// INBOUND_FILES_PER_MESSAGE files of at most INBOUND_FILE_MAX bytes.
/// A failure on one message never fails the batch.
pub fn fetch_mail_attachments(
    cfg0: &ImapConfig,
    uids: &[String],
    mailbox: &str,
) -> Result<Vec<(String, Vec<InboundAttachment>)>, ImapError> {
    let mut out: Vec<(String, Vec<InboundAttachment>)> = Vec::new();
    if uids.is_empty() {
        return Ok(out);
    }
    let mut conn = login(cfg0, mailbox)?;
    let result = (|| -> Result<(), ImapError> {
        let mut sizes: Vec<(String, i64)> = Vec::new();
        if let Ok(lines) = conn.cmd(
            "c001",
            &format!("UID FETCH {} (UID RFC822.SIZE)", uids.join(",")),
        ) {
            for line in &lines {
                // /UID (\d+)[\s\S]*?RFC822\.SIZE (\d+)/i
                if let Some(uid) = uid_in(line) {
                    if let Some(pos) = find_ci(line, "RFC822.SIZE ", 0) {
                        let rest = &line[pos + 12..];
                        let ndig = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                        if ndig > 0 {
                            if let Ok(size) = rest[..ndig].parse::<i64>() {
                                map_set(&mut sizes, uid, size);
                            }
                        }
                    }
                }
            }
        } // size gate is advisory
        for uid in uids {
            let size = sizes.iter().find(|(u, _)| u == uid).map(|(_, s)| *s);
            if let Some(size) = size {
                if size <= 0 || size > INBOUND_FETCH_MAX {
                    continue;
                }
            }
            let Ok(lines) = conn.cmd("c002", &format!("UID FETCH {uid} (UID BODY.PEEK[])")) else {
                continue; // one bad message never kills the batch
            };
            let raw = extract_literal(&lines);
            if raw.is_empty() {
                continue;
            }
            let atts: Vec<InboundAttachment> = parse_mail_attachments(&raw)
                .into_iter()
                .filter(|a| a.data.len() <= INBOUND_FILE_MAX)
                .take(INBOUND_FILES_PER_MESSAGE)
                .collect();
            if !atts.is_empty() {
                map_set(&mut out, uid.clone(), atts);
            }
        }
        Ok(())
    })();
    conn.close();
    result?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::TcpListener;
    use std::sync::{mpsc, Mutex};
    use std::thread;

    #[test]
    fn headers_values_and_dates() {
        assert_eq!(decode_header("=?UTF-8?B?aGVsbG8udHh0?="), "hello.txt");
        assert_eq!(
            decode_header("=?UTF-8?Q?caf=C3=A9_au_lait?="),
            "café au lait"
        );
        // iso-8859-1 label decodes as windows-1252 (WHATWG): 0x93 is “.
        assert_eq!(
            decode_header("=?ISO-8859-1?Q?=93caf=E9=94?="),
            "\u{201c}café\u{201d}"
        );
        assert_eq!(decode_header("=?UTF-8?Q?a?= and =?UTF-8?Q?b?="), "a and b");
        // Unknown charset: B falls back to the raw text, Q likewise.
        assert_eq!(decode_header("=?x-nope?B?aGk=?="), "aGk=");
        assert_eq!(decode_header("=?x-nope?Q?hi=20there?="), "hi=20there");
        assert_eq!(decode_header("plain subject"), "plain subject");
        assert_eq!(decode_header("=?UTF-8?X?nope?="), "=?UTF-8?X?nope?=");

        let (v, rest) = parse_imap_value("(\"a\\\"b\" NIL 123 atom) tail");
        assert_eq!(
            v,
            ImapValue::List(vec![
                ImapValue::Str("a\"b".into()),
                ImapValue::Null,
                ImapValue::Num(123.0),
                ImapValue::Str("atom".into()),
            ])
        );
        assert_eq!(rest, " tail");
        // Alternation order: NILX is NIL + "X", 123abc is 123 + "abc".
        assert_eq!(parse_imap_value("NILX"), (ImapValue::Null, "X".into()));
        assert_eq!(
            parse_imap_value("123abc"),
            (ImapValue::Num(123.0), "abc".into())
        );
        assert_eq!(parse_imap_value(""), (ImapValue::Null, "".into()));
        assert_eq!(
            parse_imap_value("\\HasNoChildren"),
            (ImapValue::Str("\\HasNoChildren".into()), "".into())
        );
        let (v, _) = parse_imap_value("((\"Name\" NIL \"mbox\" \"host\"))");
        assert_eq!(addr_text(&v.as_list().unwrap()[0]), "Name <mbox@host>");

        assert_eq!(
            internal_date_to_iso("15-Sep-2026 10:23:45 +0000"),
            "2026-09-15"
        );
        assert_eq!(internal_date_to_iso("5-sep-2026"), "2026-09-05");
        assert_eq!(internal_date_to_iso("15-Xxx-2026"), "");
        assert_eq!(internal_date_to_iso("bogus"), "");
        assert_eq!(
            internal_date_time_to_iso("17-Sep-2026 12:00:00 +0000"),
            "2026-09-17T12:00:00Z"
        );
        assert_eq!(internal_date_time_to_iso("17-Sep-2026"), "2026-09-17");
        assert_eq!(internal_date_time_to_iso("bogus"), "");

        assert_eq!(
            extract_email("Acela <Acela@Example.COM>"),
            "acela@example.com"
        );
        assert_eq!(extract_email("bare@Example.com"), "bare@example.com");
        assert_eq!(extract_email("no address"), "no address");
        assert_eq!(extract_email("<a@b>"), "a@b");
    }

    #[test]
    fn gv_quotes_mime_and_missed_calls() {
        assert_eq!(
            parse_gv_number("12014720451.15139672841.X47VN2Z@txt.voice.google.com"),
            "5139672841"
        );
        assert_eq!(
            parse_gv_number("15553334444@mms.voice.google.com"),
            "5553334444"
        );
        assert_eq!(
            parse_gv_number("5551112222@txt.voice.google.com"),
            "5551112222"
        );
        assert_eq!(parse_gv_number("friend@example.com"), "");
        assert_eq!(
            gv_number_from(
                "Google Voice <voice-noreply@google.com>",
                "New text message from Acela (513) 967-2841",
                "<x@grandcentral.bounces.google.com>"
            ),
            "5139672841"
        );
        assert_eq!(
            gv_number_from("a@b.c", "call (513) 967-2841", "<x@y.z>"),
            ""
        );

        assert_eq!(
            strip_gv_footer(
                "hey mom\n\nTo respond to this text message, reply to this email or visit Google Voice. YOUR ACCOUNT <https://voice.google.com>"
            ),
            "hey mom"
        );
        assert_eq!(
            strip_gv_footer(
                "<https://voice.google.com>\nhello\nYOUR ACCOUNT <https://voice.google.com> HELP"
            ),
            "hello"
        );

        assert_eq!(
            strip_email_quotes(
                "new stuff\n\nOn Tue, Sep 15, 2026 at 9:17 PM Sefu <s@x> wrote:\n> old"
            ),
            "new stuff"
        );
        assert_eq!(strip_email_quotes("hi\n-- \nSignature\nmore"), "hi");
        assert_eq!(
            strip_email_quotes("hi\n-----Original Message-----\nFrom: a@b"),
            "hi"
        );
        assert_eq!(
            strip_email_quotes("hi\nFrom: a@b\nSent: today\nTo: c@d\nSubject: x\nold"),
            "hi"
        );
        // Jammed single-line Gmail header with a > marker after it.
        assert_eq!(
            strip_email_quotes("ABBYVIP On Tue, Sep 15, 2026 at 9:17 PM Sefu <s@x> wrote: > old"),
            "ABBYVIP"
        );
        // A fresh sentence is never cut.
        assert_eq!(
            strip_email_quotes("On Friday, she wrote: hello there"),
            "On Friday, she wrote: hello there"
        );
        // Fully quoted body is never blanked.
        assert_eq!(strip_email_quotes("> only quoted"), "> only quoted");

        let multipart = "Content-Type: multipart/alternative; boundary=\"x\"\r\n\r\n--x\r\nContent-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: base64\r\n\r\naGVsbG8gd29ybGQ=\r\n--x\r\nContent-Type: text/html\r\n\r\n<b>hello</b>\r\n--x--";
        assert_eq!(decode_mime_text(multipart).as_deref(), Some("hello world"));
        let qp = "Content-Type: text/plain\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\ncaf=C3=A9 =\r\ncontinued";
        assert_eq!(decode_mime_text(qp).as_deref(), Some("café continued\n")); // TS keeps the appended newline
        assert_eq!(decode_mime_text("just text"), None);
        assert_eq!(
            decode_mime_text("Content-Type: text/html\r\n\r\n<b>x</b>"),
            None
        );

        let body = "<https://voice.google.com>\nHello,\n\nYou missed a call from Acela (513) 967-2841.\ncall back";
        let r = parse_missed_call(
            "Google Voice <voice-noreply@google.com>",
            "New missed call from Acela.",
            body,
        )
        .unwrap();
        assert_eq!(r.name, "Acela");
        assert_eq!(r.digits, "5139672841");
        assert!(
            parse_missed_call("friend@example.com", "New missed call from Acela.", body).is_none()
        );
        assert!(parse_missed_call(
            "voice-noreply@google.com",
            "New text message from Acela (SMS)",
            body
        )
        .is_none());
        let dots = parse_missed_call(
            "voice-noreply@google.com",
            "New missed call from Bob.",
            "You missed a call from Bob 513.967.2841.",
        )
        .unwrap();
        assert_eq!(dots.digits, "5139672841");
    }

    #[test]
    fn attachment_parser_cases() {
        let raw = [
            "From: File Friend <friend@example.com>",
            "Content-Type: multipart/mixed; boundary=\"b1\"",
            "",
            "--b1",
            "Content-Type: text/plain; charset=\"utf-8\"",
            "",
            "Here is the contract.",
            "--b1",
            "Content-Type: application/pdf; name=\"contract.pdf\"",
            "Content-Transfer-Encoding: base64",
            "Content-Disposition: attachment; filename=\"contract.pdf\"",
            "",
            "JVBERi0xLjQK",
            "--b1--",
            "",
        ]
        .join("\r\n");
        let atts = parse_mail_attachments(&raw);
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].filename, "contract.pdf");
        assert_eq!(atts[0].mime, "application/pdf");
        assert_eq!(atts[0].data, b"%PDF-1.4\n");

        let qp = "Content-Type: multipart/mixed; boundary=\"q\"\r\n\r\n--q\r\nContent-Type: text/plain; name=\"note.txt\"\r\nContent-Transfer-Encoding: quoted-printable\r\nContent-Disposition: attachment; filename=\"note.txt\"\r\n\r\nHello=2C=20world!\r\n--q--";
        let atts = parse_mail_attachments(qp);
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].data, b"Hello, world!");

        let enc = "Content-Type: multipart/mixed; boundary=\"e\"\r\n\r\n--e\r\nContent-Type: application/pdf\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"=?UTF-8?B?aGVsbG8udHh0?=\"\r\n\r\nQUJD\r\n--e--";
        assert_eq!(parse_mail_attachments(enc)[0].filename, "hello.txt");

        let r2231 = "Content-Type: multipart/mixed; boundary=\"r\"\r\n\r\n--r\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename*=utf-8''%E2%82%ACuro.pdf\r\n\r\nQUJD\r\n--r--";
        assert_eq!(parse_mail_attachments(r2231)[0].filename, "€uro.pdf");

        let cont = "Content-Type: multipart/mixed; boundary=\"c\"\r\n\r\n--c\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename*0*=utf-8''%E2%82%ACuro-; filename*1*=report.pdf\r\n\r\nQUJD\r\n--c--";
        assert_eq!(parse_mail_attachments(cont)[0].filename, "€uro-report.pdf");

        let nested = "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n--outer\r\nContent-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n--inner\r\nContent-Type: text/plain\r\n\r\nhello\r\n--inner--\r\n--outer\r\nContent-Type: application/pdf; name=\"a.pdf\"\r\nContent-Transfer-Encoding: base64\r\n\r\nQUJD\r\n--outer--";
        let atts = parse_mail_attachments(nested);
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].filename, "a.pdf");
        assert_eq!(atts[0].data, b"ABC");

        assert!(parse_mail_attachments("From: x@y.z\r\nSubject: hi\r\n\r\njust text").is_empty());
        assert!(parse_mail_attachments("not a message at all {{{").is_empty());
        // Inline part without a filename is not a file; zero-byte too.
        let inline = "Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n--rel\r\nContent-Type: image/png\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: inline\r\nContent-ID: <img1>\r\n\r\niVBORw0KGgo=\r\n--rel--";
        assert!(parse_mail_attachments(inline).is_empty());
        let zero = "Content-Type: multipart/mixed; boundary=\"z\"\r\n\r\n--z\r\nContent-Type: application/pdf; name=\"empty.pdf\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"empty.pdf\"\r\n\r\n--z--";
        assert!(parse_mail_attachments(zero).is_empty());
    }

    // ---------- stub IMAP server ----------

    fn cfg(port: u16) -> ImapConfig {
        ImapConfig {
            host: "127.0.0.1".into(),
            port,
            user: "me@example.com".into(),
            pass: "hunter2".into(),
            secure: false,
            notes_folder: "Notes".into(),
        }
    }

    /// Accept `conns` connections; `handler` maps a command (tag
    /// stripped) to a response template where `{tag}` is substituted.
    /// Returns the port and a receiver of every command line seen.
    fn stub_server<F>(
        conns: usize,
        greeting: &'static str,
        handler: F,
    ) -> (u16, mpsc::Receiver<String>)
    where
        F: Fn(&str) -> String + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        let handler = Arc::new(handler);
        thread::spawn(move || {
            for _ in 0..conns {
                let Ok((sock, _)) = listener.accept() else {
                    break;
                };
                sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut writer = sock;
                let _ = writer.write_all(greeting.as_bytes());
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {}
                    }
                    let line = line.trim_end_matches("\r\n").to_string();
                    let _ = tx.send(line.clone());
                    let mut split = line.splitn(2, ' ');
                    let tag = split.next().unwrap_or("").to_string();
                    let cmd = split.next().unwrap_or("");
                    if cmd.to_ascii_uppercase().starts_with("LOGOUT") {
                        let _ = writer
                            .write_all(format!("* BYE bye\r\n{tag} OK logged out\r\n").as_bytes());
                        break;
                    }
                    let resp = handler(cmd).replace("{tag}", &tag);
                    if writer.write_all(resp.as_bytes()).is_err() {
                        break;
                    }
                }
            }
        });
        (port, rx)
    }

    fn drain(rx: &mpsc::Receiver<String>) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.recv_timeout(Duration::from_millis(300)) {
            out.push(cmd);
        }
        out
    }

    fn envelope(subject: &str, from: (&str, &str, &str), to: &[(&str, &str)], mid: &str) -> String {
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
            "(\"Wed, 17 Sep 2026 12:00:00 +0000\" \"{subject}\" ({}) NIL NIL {to_list} NIL NIL NIL \"{mid}\")",
            addr(from.0, from.1, from.2)
        )
    }

    fn fetch_env(uid: &str, internal: &str, env: &str) -> String {
        format!("* 1 FETCH (UID {uid} INTERNALDATE \"{internal}\" ENVELOPE {env})\r\n")
    }

    fn fetch_text(uid: &str, text: &str) -> String {
        format!(
            "* 1 FETCH (UID {uid} BODY[TEXT] {{{}}}\r\n{text}\r\n)\r\n",
            text.len()
        )
    }

    #[test]
    fn unseen_starred_and_validate_over_stub() {
        let env11 = envelope(
            "=?UTF-8?Q?caf=C3=A9_plans?=",
            ("File Friend", "friend", "example.com"),
            &[("me", "example.com"), ("pal", "example.com")],
            "<m11@example.com>",
        );
        let env12 = envelope(
            "New text message from Acela (513) 967-2841",
            (
                "Acela (SMS)",
                "12014720451.15139672841.TOK",
                "txt.voice.google.com",
            ),
            &[("me", "example.com")],
            "<m12@google.com>",
        );
        let text11 = "Content-Type: text/html\r\n\r\nHello   world";
        let text12 = "Content-Type: multipart/alternative; boundary=\"x\"\r\n\r\n--x\r\nContent-Type: text/plain; charset=\"utf-8\"\r\nContent-Transfer-Encoding: quoted-printable\r\n\r\nhey there\n\nTo respond to this text message, reply to this email.\r\n--x--";
        let rp12 = "Return-Path: <bounce@grandcentral.bounces.google.com>\r\n\r\n";
        let handler = move |cmd: &str| -> String {
            let up = cmd.to_ascii_uppercase();
            if up.starts_with("LOGIN") {
                "{tag} OK logged in\r\n".into()
            } else if up.starts_with("SELECT") {
                "* 2 EXISTS\r\n{tag} OK selected\r\n".into()
            } else if up.contains("SEARCH UNSEEN") {
                "* SEARCH 11 12\r\n{tag} OK searched\r\n".into()
            } else if up.contains("SEARCH FLAGGED") {
                "* SEARCH 12\r\n{tag} OK searched\r\n".into()
            } else if up.contains("ENVELOPE") {
                let mut s = String::new();
                if cmd.contains("11") {
                    s += &fetch_env("11", "17-Sep-2026 12:00:00 +0000", &env11);
                }
                if cmd.contains("12") {
                    s += &fetch_env("12", "17-Sep-2026 13:00:00 +0000", &env12);
                }
                s + "{tag} OK envelopes\r\n"
            } else if up.contains("BODY.PEEK[TEXT]") {
                let mut s = String::new();
                if cmd.contains("11") {
                    s += &fetch_text("11", text11);
                }
                if cmd.contains("12") {
                    s += &fetch_text("12", text12);
                }
                s + "{tag} OK text\r\n"
            } else if up.contains("HEADER.FIELDS") {
                format!(
                    "* 1 FETCH (UID 11 BODY[HEADER.FIELDS (RETURN-PATH)] {{0}}\r\n\r\n)\r\n* 1 FETCH (UID 12 BODY[HEADER.FIELDS (RETURN-PATH)] {{{}}}\r\n{rp12}\r\n)\r\n{{tag}} OK hdrs\r\n",
                    rp12.len()
                )
            } else if up.contains("UID STORE") {
                "{tag} OK stored\r\n".into()
            } else {
                "{tag} BAD unknown\r\n".into()
            }
        };
        let (port, rx) = stub_server(3, "* OK fake-imap ready\r\n", handler);

        validate_imap(&cfg(port)).unwrap();

        let mails = fetch_unseen(&cfg(port), 50, "INBOX", 4000).unwrap();
        assert_eq!(mails.len(), 2);
        assert_eq!(mails[0].uid, "11");
        assert_eq!(mails[0].from, "File Friend <friend@example.com>");
        assert_eq!(mails[0].subject, "café plans");
        assert_eq!(mails[0].to, vec!["me@example.com", "pal@example.com"]);
        assert_eq!(mails[0].date, "2026-09-17");
        assert_eq!(mails[0].date_time, "2026-09-17T12:00:00Z");
        assert_eq!(mails[0].body, "Hello world");
        assert_eq!(mails[0].message_id, "<m11@example.com>");
        assert_eq!(mails[1].body, "hey there");
        assert_eq!(
            mails[1].return_path,
            "<bounce@grandcentral.bounces.google.com>"
        );
        assert_eq!(
            gv_number_from(&mails[1].from, &mails[1].subject, &mails[1].return_path),
            "5139672841"
        );

        let starred = fetch_starred(&cfg(port), 200).unwrap();
        assert_eq!(starred.len(), 1);
        assert_eq!(starred[0].uid, "12");
        assert_eq!(starred[0].snippet, "hey there");

        let cmds = drain(&rx);
        assert!(
            cmds.iter()
                .any(|c| c.contains("UID STORE 11,12 +FLAGS (\\Seen)")),
            "{cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("LOGIN \"me@example.com\"")),
            "{cmds:?}"
        );
        // The password only ever travels in the LOGIN command itself.
        assert_eq!(
            cmds.iter().filter(|c| c.contains("hunter2")).count(),
            3,
            "{cmds:?}"
        );
    }

    #[test]
    fn errors_carry_ts_statuses() {
        // Config validation, before any socket.
        let mut c = cfg(993);
        c.host = "  ".into();
        let e = validate_imap(&c).unwrap_err();
        assert_eq!(
            (e.status, e.message.as_str()),
            (400, "mail host is required")
        );
        let mut c = cfg(993);
        c.pass = String::new();
        assert_eq!(validate_imap(&c).unwrap_err().status, 400);

        // Auth refusal -> 401, message verbatim.
        let (port, _rx) = stub_server(1, "* OK ready\r\n", |cmd| {
            if cmd.to_ascii_uppercase().starts_with("LOGIN") {
                "{tag} NO [AUTHENTICATIONFAILED] Invalid credentials\r\n".into()
            } else {
                "{tag} OK\r\n".into()
            }
        });
        let e = validate_imap(&cfg(port)).unwrap_err();
        assert_eq!(e.status, 401);
        assert_eq!(
            e.message,
            "mail server refused: [AUTHENTICATIONFAILED] Invalid credentials"
        );
        assert!(!e.message.contains("hunter2"));

        // Non-auth refusal -> 502.
        let (port, _rx) = stub_server(1, "* OK ready\r\n", |cmd| {
            let up = cmd.to_ascii_uppercase();
            if up.starts_with("LOGIN") {
                "{tag} OK\r\n".into()
            } else if up.starts_with("SELECT") {
                "{tag} NO Mailbox does not exist\r\n".into()
            } else {
                "{tag} OK\r\n".into()
            }
        });
        let e = validate_imap(&cfg(port)).unwrap_err();
        assert_eq!(e.status, 502);
        assert_eq!(e.message, "mail server refused: Mailbox does not exist");

        // Bad greeting.
        let (port, _rx) = stub_server(1, "* BYE go away\r\n", |_| "{tag} OK\r\n".into());
        let e = validate_imap(&cfg(port)).unwrap_err();
        assert_eq!(e.status, 502);
        assert_eq!(
            e.message,
            "mail server did not greet properly: * BYE go away"
        );

        // Closed port.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = listener.local_addr().unwrap().port();
        drop(listener);
        let e = validate_imap(&cfg(closed)).unwrap_err();
        assert_eq!(e.status, 0);
        assert!(
            e.message.starts_with(&format!(
                "mail server not reachable (127.0.0.1:{closed}) \u{2014} "
            )),
            "{}",
            e.message
        );

        // Implicit TLS against a plaintext stub fails at connect.
        let (port, _rx) = stub_server(1, "* OK ready\r\n", |_| "{tag} OK\r\n".into());
        let mut c = cfg(port);
        c.secure = true;
        let e = validate_imap(&c).unwrap_err();
        assert_eq!(e.status, 0);
        assert!(
            e.message.starts_with("mail server not reachable"),
            "{}",
            e.message
        );
    }

    #[test]
    fn sent_harvest_lookup_and_attachments_over_stub() {
        // Boxes: INBOX (GV forwards 21/22, mail 41, attachment mail
        // 51/52), [Gmail]/Sent Mail (31/32, mail 42). LIST also offers
        // "Sent Items" — the Gmail name wins by the TS test order.
        let box_state = Arc::new(Mutex::new(String::new()));
        let env = |uid: &str| -> (String, String) {
            // (internaldate, envelope)
            match uid {
                "21" => (
                    "16-Sep-2026 10:00:00 +0000".into(),
                    envelope(
                        "New text message from Acela (513) 967-2841",
                        (
                            "Acela (SMS)",
                            "12014720451.15139672841.TOK",
                            "txt.voice.google.com",
                        ),
                        &[("me", "example.com")],
                        "<gv21@google.com>",
                    ),
                ),
                "22" => (
                    "17-Sep-2026 10:00:00 +0000".into(),
                    envelope(
                        "New text message from Acela (513) 967-2841",
                        (
                            "Acela (SMS)",
                            "12014720451.15139672841.TOK",
                            "txt.voice.google.com",
                        ),
                        &[("me", "example.com")],
                        "<gv22@google.com>",
                    ),
                ),
                "31" => (
                    "17-Sep-2026 12:00:00 +0000".into(),
                    envelope(
                        "Sent deck",
                        ("Me", "me", "example.com"),
                        &[("friend", "example.com")],
                        "<ext31@mail>",
                    ),
                ),
                "32" => (
                    "17-Sep-2026 12:30:00 +0000".into(),
                    envelope(
                        "Relay notes",
                        ("Me", "me", "example.com"),
                        &[("friend", "example.com"), ("noreply", "example.com")],
                        "<relay32@relay>",
                    ),
                ),
                "41" => (
                    "16-Sep-2026 09:00:00 +0000".into(),
                    envelope(
                        "older",
                        ("Pal", "pal", "example.com"),
                        &[("me", "example.com")],
                        "<m41@example.com>",
                    ),
                ),
                "42" => (
                    "17-Sep-2026 09:00:00 +0000".into(),
                    envelope(
                        "newer",
                        ("Me", "me", "example.com"),
                        &[("pal", "example.com")],
                        "<m42@example.com>",
                    ),
                ),
                _ => (
                    "17-Sep-2026 12:00:00 +0000".into(),
                    envelope("x", (" ", "x", "y.z"), &[], "<x@y.z>"),
                ),
            }
        };
        let raw51 = "Content-Type: multipart/mixed; boundary=\"b1\"\r\n\r\n--b1\r\nContent-Type: text/plain\r\n\r\nhere\r\n--b1\r\nContent-Type: application/pdf; name=\"contract.pdf\"\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: attachment; filename=\"contract.pdf\"\r\n\r\nJVBERi0xLjQK\r\n--b1--\r\n";
        let state = box_state.clone();
        let handler = move |cmd: &str| -> String {
            let up = cmd.to_ascii_uppercase();
            let mut box_name = state.lock().unwrap();
            if up.starts_with("LOGIN") {
                "{tag} OK logged in\r\n".into()
            } else if up.starts_with("LIST") {
                "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\HasNoChildren) \"/\" \"Sent Items\"\r\n* LIST (\\HasNoChildren) \"/\" \"[Gmail]/Sent Mail\"\r\n{tag} OK listed\r\n".into()
            } else if up.starts_with("SELECT") || up.starts_with("EXAMINE") {
                let name = cmd.split('"').nth(1).unwrap_or("INBOX").to_string();
                *box_name = name;
                "* 2 EXISTS\r\n{tag} OK selected\r\n".into()
            } else if up.contains("SEARCH") {
                let ids = if up.contains("HEADER MESSAGE-ID") {
                    if cmd.contains("<m42@example.com>") && box_name.contains("Sent") {
                        "42"
                    } else {
                        ""
                    }
                } else if up.contains("OR FROM") {
                    if box_name.contains("Sent") {
                        "42"
                    } else {
                        "41"
                    }
                } else if up.contains("SEARCH UID ") {
                    // watermark: UID 32:* -> 32; UID 33:* -> none
                    if up.contains("UID 32:*") {
                        "32"
                    } else {
                        ""
                    }
                } else if box_name.contains("Sent") {
                    "31 32"
                } else {
                    "21 22"
                };
                if ids.is_empty() {
                    "* SEARCH\r\n{tag} OK searched\r\n".into()
                } else {
                    format!("* SEARCH {ids}\r\n{{tag}} OK searched\r\n")
                }
            } else if up.contains("RFC822.SIZE") {
                "* 1 FETCH (UID 51 RFC822.SIZE 500)\r\n* 1 FETCH (UID 52 RFC822.SIZE 999999999)\r\n{tag} OK sizes\r\n".into()
            } else if up.contains("BODY.PEEK[]") {
                format!(
                    "* 1 FETCH (UID 51 BODY[] {{{}}}\r\n{raw51}\r\n)\r\n{{tag}} OK bodies\r\n",
                    raw51.len()
                )
            } else if up.contains("BODY.PEEK[TEXT]") {
                let mut s = String::new();
                for uid in ["31", "32", "41", "42"] {
                    if cmd.contains(uid) {
                        s += &fetch_text(uid, &format!("body of {uid}"));
                    }
                }
                s + "{tag} OK text\r\n"
            } else if up.contains("HEADER.FIELDS") {
                "* 1 FETCH (UID 21 BODY[HEADER.FIELDS (RETURN-PATH)] {0}\r\n\r\n)\r\n* 1 FETCH (UID 22 BODY[HEADER.FIELDS (RETURN-PATH)] {0}\r\n\r\n)\r\n{tag} OK hdrs\r\n".into()
            } else if up.contains("ENVELOPE") {
                // UID FETCH list, or the seq FETCH for harvesting.
                let mut s = String::new();
                let uids: Vec<&str> = if up.starts_with("FETCH") {
                    vec!["31", "32"]
                } else {
                    ["21", "22", "31", "32", "41", "42"]
                        .into_iter()
                        .filter(|u| cmd.contains(u))
                        .collect()
                };
                for uid in uids {
                    let (internal, e) = env(uid);
                    s += &fetch_env(uid, &internal, &e);
                }
                s + "{tag} OK envelopes\r\n"
            } else {
                "{tag} BAD unknown\r\n".into()
            }
        };
        let (port, rx) = stub_server(8, "* OK fake-imap ready\r\n", handler);

        // SMS harvest + GV thread head.
        let harvest = harvest_recent_sms(&cfg(port), 14).unwrap();
        assert_eq!(harvest.scanned, 2);
        assert_eq!(harvest.conversations.len(), 1);
        let conv = &harvest.conversations[0];
        assert_eq!(conv.number, "5139672841");
        assert_eq!(conv.name, "Acela");
        assert_eq!(conv.count, 2);
        assert_eq!(conv.last_date, "2026-09-17");
        assert_eq!(
            conv.reply_to.as_ref().unwrap().message_id,
            "<gv22@google.com>"
        );
        let head = latest_gv_forward(&cfg(port), "5139672841", 30)
            .unwrap()
            .unwrap();
        assert_eq!(head.message_id, "<gv22@google.com>");
        assert!(latest_gv_forward(&cfg(port), "123", 30).unwrap().is_none());

        // Sent-mail backfill + watermark.
        let r1 = fetch_sent_mail(&cfg(port), None, 90, 200).unwrap();
        assert_eq!(r1.mailbox.as_deref(), Some("[Gmail]/Sent Mail"));
        assert_eq!(r1.items.len(), 2);
        assert_eq!(r1.max_uid, Some(32));
        assert_eq!(r1.items[0].to, vec!["friend@example.com"]);
        assert_eq!(r1.items[0].date, "2026-09-17T12:00:00Z");
        assert_eq!(r1.items[0].body, "body of 31");
        let r2 = fetch_sent_mail(&cfg(port), Some(31), 90, 200).unwrap();
        assert_eq!(r2.items.len(), 1);
        assert_eq!(r2.items[0].uid, "32");

        // Sent-contact harvest: self + noreply excluded.
        let contacts =
            harvest_sent_contacts(&cfg(port), 40, &["me@example.com".to_string()]).unwrap();
        assert_eq!(contacts.len(), 1);
        assert_eq!(contacts[0].email, "friend@example.com");
        assert_eq!(contacts[0].count, 2);

        // Latest email with pal: the sent one is newer.
        let latest = latest_email_with(&cfg(port), "pal@example.com", 1500)
            .unwrap()
            .unwrap();
        assert_eq!(latest.mailbox, "sent");
        assert_eq!(latest.uid, "42");
        assert_eq!(latest.direction, "out");
        assert_eq!(latest.body, "body of 42");
        assert!(latest_email_with(&cfg(port), "not-an-email", 1500)
            .unwrap()
            .is_none());

        // Message-ID lookup finds it in Sent.
        let found = lookup_envelopes_by_message_id(
            &cfg(port),
            &["<m42@example.com>".to_string(), "<nope@x>".to_string()],
        )
        .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, "<m42@example.com>");
        assert_eq!(found[0].1.to, vec!["pal@example.com"]);

        // Attachments: size gate skips 52.
        let atts =
            fetch_mail_attachments(&cfg(port), &["51".to_string(), "52".to_string()], "INBOX")
                .unwrap();
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].0, "51");
        assert_eq!(atts[0].1[0].filename, "contract.pdf");
        assert_eq!(atts[0].1[0].data, b"%PDF-1.4\n");
        assert!(fetch_mail_attachments(&cfg(port), &[], "INBOX")
            .unwrap()
            .is_empty());

        let cmds = drain(&rx);
        assert!(
            cmds.iter()
                .any(|c| c.contains("EXAMINE \"[Gmail]/Sent Mail\"")),
            "{cmds:?}"
        );
        assert!(
            cmds.iter().any(|c| c.contains("UID SEARCH UID 32:*")),
            "{cmds:?}"
        );
        assert_eq!(
            cmds.iter().filter(|c| c.contains("BODY.PEEK[]")).count(),
            1,
            "{cmds:?}"
        );
    }
}

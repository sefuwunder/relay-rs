//! Env/config parity with the Bun server (`src/server.ts`).
//!
//! - `PORT` env, default 3006 (`Number(process.env.PORT || 3006)`).
//! - Settings live in `./data/config.json`, merged over the same defaults
//!   the TS `bootSettings()` uses: known sections only, unknown fields
//!   *inside* a section survive the spread (and the next save), a missing
//!   or unparseable file keeps defaults silently.
//! - Secrets (SMTP/IMAP passwords, Matrix token, iCal URL, Google tokens)
//!   are stored here and never logged or returned by the API; the settings
//!   route (a later unit) reports presence only.
//!
//! Settings are kept as a JSON value rather than typed structs so the
//! merge/spread semantics — including odd types a hand-edited config might
//! carry — match the TS exactly. Typed access goes through the helpers.

use serde_json::{json, Map, Value};
use std::fs;
use std::path::Path;

pub const DEFAULT_PORT: u16 = 3006;
/// Contacts cap, and people-per-group cap (you included). Defined in db.
pub use crate::db::MAX_PEOPLE;

const SECTIONS: [&str; 5] = ["smtp", "imap", "matrix", "google", "calendar"];

/// `Number(process.env.PORT || 3006)`: unset/empty is 3006; a set value goes
/// through JS `Number()` (whitespace trimmed, hex allowed, fractions
/// truncated by the bind). NaN / out-of-range is a startup error, as it is
/// for `Bun.serve`.
pub fn parse_port(raw: Option<&str>) -> Result<u16, String> {
    let Some(s) = raw else {
        return Ok(DEFAULT_PORT);
    };
    if s.is_empty() {
        return Ok(DEFAULT_PORT);
    }
    let t = s.trim();
    if t.is_empty() {
        return Ok(0); // Number(" ") === 0
    }
    let n: f64 = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(hex, 16)
            .map(|v| v as f64)
            .map_err(|_| format!("invalid PORT: {s:?}"))?
    } else {
        t.parse::<f64>()
            .map_err(|_| format!("invalid PORT: {s:?}"))?
    };
    if !n.is_finite() || n < 0.0 || n > 65535.0 {
        return Err(format!("invalid PORT: {s:?}"));
    }
    Ok(n as u16)
}

fn default_settings() -> Value {
    json!({
        "smtp": { "host": "", "port": 465, "secure": "ssl", "user": "", "pass": "", "from": "", "fromName": "" },
        "imap": { "host": "", "port": 993, "user": "", "pass": "", "notes_folder": "Notes" },
        "matrix": { "homeserver": "", "token": "", "userId": "" },
        "google": { "clientId": "", "clientSecret": "", "accessToken": "", "refreshToken": "", "expiresAt": 0, "email": "" },
        "calendar": { "feedUrl": "", "lastSyncAt": "" },
    })
}

#[derive(Clone, Debug)]
pub struct Settings {
    value: Value,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            value: default_settings(),
        }
    }
}

impl Settings {
    /// `bootSettings()`: read `data/config.json` if present, spread each
    /// known section over its defaults, keep defaults on any failure.
    pub fn load(path: &Path) -> Settings {
        let parsed: Option<Value> = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        let Some(Value::Object(file)) = parsed else {
            return Settings::default();
        };
        let mut merged = default_settings();
        let out = merged.as_object_mut().expect("defaults are an object");
        for section in SECTIONS {
            let Some(incoming) = file.get(section) else {
                continue;
            };
            let base = out
                .get_mut(section)
                .and_then(Value::as_object_mut)
                .expect("default section is an object");
            match incoming {
                Value::Object(fields) => {
                    for (k, v) in fields {
                        base.insert(k.clone(), v.clone());
                    }
                }
                // JS object spread of a string/array copies index keys;
                // spread of number/bool/null copies nothing.
                Value::String(s) => {
                    for (i, ch) in s.chars().enumerate() {
                        base.insert(i.to_string(), Value::String(ch.to_string()));
                    }
                }
                Value::Array(items) => {
                    for (i, v) in items.iter().enumerate() {
                        base.insert(i.to_string(), v.clone());
                    }
                }
                _ => {}
            }
        }
        Settings { value: merged }
    }

    /// `saveSettings()`: pretty JSON (2-space), no trailing newline.
    /// Written atomically (temp file in the same directory + rename, so
    /// a crash mid-save never leaves a truncated config) and, on Unix,
    /// mode 0600 — the file holds SMTP/IMAP passwords, the Matrix
    /// token, and Google tokens. The Bun original writes it directly
    /// with default permissions; contents are identical either way.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => {
                fs::create_dir_all(parent)?;
                parent.to_path_buf()
            }
            _ => std::path::PathBuf::from("."),
        };
        let text = serde_json::to_string_pretty(&self.value).expect("settings serialize");
        // Unique per save: concurrent saves (settings POST, calendar
        // sync, token refresh) must not share a temp file.
        static SAVE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SAVE_SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let tmp = parent.join(format!(".config.json.tmp-{}-{seq}", std::process::id()));
        let result = (|| -> std::io::Result<()> {
            fs::write(&tmp, &text)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
            }
            fs::rename(&tmp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub fn get(&self, section: &str, field: &str) -> Option<&Value> {
        self.value.get(section)?.get(field)
    }

    pub fn set(&mut self, section: &str, field: &str, v: Value) {
        if let Some(obj) = self.value.get_mut(section).and_then(Value::as_object_mut) {
            obj.insert(field.to_string(), v);
        }
    }

    /// JS truthiness of a settings field (`!!settings.smtp.host`).
    pub fn truthy(&self, section: &str, field: &str) -> bool {
        match self.get(section, field) {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Array(_)) | Some(Value::Object(_)) => true,
        }
    }

    /// String field, "" when missing or not a string.
    pub fn string(&self, section: &str, field: &str) -> &str {
        self.get(section, field)
            .and_then(Value::as_str)
            .unwrap_or("")
    }

    /// `settings[section] = { ...settings[section], ...vals }` (the
    /// settings POST route): object fields spread over the section;
    /// a string/array spreads index keys; anything else spreads nothing.
    pub fn merge_section(&mut self, section: &str, vals: &Value) {
        let Some(base) = self.value.get_mut(section).and_then(Value::as_object_mut) else {
            return;
        };
        match vals {
            Value::Object(fields) => {
                for (k, v) in fields {
                    base.insert(k.clone(), v.clone());
                }
            }
            Value::String(s) => {
                for (i, ch) in s.chars().enumerate() {
                    base.insert(i.to_string(), Value::String(ch.to_string()));
                }
            }
            Value::Array(items) => {
                for (i, v) in items.iter().enumerate() {
                    base.insert(i.to_string(), v.clone());
                }
            }
            _ => {}
        }
    }

    pub fn section(&self, section: &str) -> Map<String, Value> {
        self.value
            .get(section)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    }

    // Readiness checks, verbatim from server.ts.
    pub fn smtp_ready(&self) -> bool {
        self.truthy("smtp", "host") && self.truthy("smtp", "from")
    }
    pub fn imap_ready(&self) -> bool {
        self.truthy("imap", "host") && self.truthy("imap", "user")
    }
    pub fn matrix_ready(&self) -> bool {
        self.truthy("matrix", "homeserver") && self.truthy("matrix", "token")
    }
    pub fn google_ready(&self) -> bool {
        self.truthy("google", "clientId") && self.truthy("google", "refreshToken")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "relay-rs-config-test-{}-{}",
            std::process::id(),
            tag
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn port_parity() {
        assert_eq!(parse_port(None), Ok(3006));
        assert_eq!(parse_port(Some("")), Ok(3006));
        assert_eq!(parse_port(Some("3007")), Ok(3007));
        assert_eq!(parse_port(Some(" 3007 ")), Ok(3007));
        assert_eq!(parse_port(Some("0")), Ok(0));
        assert_eq!(parse_port(Some(" ")), Ok(0));
        assert_eq!(parse_port(Some("0xbc6")), Ok(3014));
        assert!(parse_port(Some("abc")).is_err());
        assert!(parse_port(Some("70000")).is_err());
        assert!(parse_port(Some("-1")).is_err());
    }

    #[test]
    fn defaults_match_ts() {
        let s = Settings::default();
        assert_eq!(s.get("smtp", "port"), Some(&json!(465)));
        assert_eq!(s.get("smtp", "secure"), Some(&json!("ssl")));
        assert_eq!(s.get("imap", "port"), Some(&json!(993)));
        assert_eq!(s.string("imap", "notes_folder"), "Notes");
        assert_eq!(s.get("google", "expiresAt"), Some(&json!(0)));
        assert!(!s.smtp_ready() && !s.imap_ready() && !s.matrix_ready() && !s.google_ready());
    }

    #[test]
    fn load_merges_sections_and_keeps_unknown_fields() {
        let dir = temp_dir("merge");
        let path = dir.join("config.json");
        fs::write(
            &path,
            r#"{
              "smtp": {"host": "mail.example.com", "from": "me@example.com", "custom": 1},
              "matrix": {"homeserver": "https://matrix.example.com", "token": "sekrit"},
              "unknownSection": {"x": 1}
            }"#,
        )
        .unwrap();
        let s = Settings::load(&path);
        assert!(s.smtp_ready());
        assert!(s.matrix_ready());
        assert!(!s.imap_ready());
        // Untouched defaults survive; unknown in-section field survives;
        // unknown top-level section is dropped (bootSettings picks sections).
        assert_eq!(s.get("smtp", "port"), Some(&json!(465)));
        assert_eq!(s.get("smtp", "custom"), Some(&json!(1)));
        assert!(s.get("unknownSection", "x").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_or_broken_keeps_defaults() {
        let dir = temp_dir("broken");
        assert_eq!(
            Settings::load(&dir.join("nope.json")).get("smtp", "port"),
            Some(&json!(465))
        );
        let path = dir.join("config.json");
        fs::write(&path, "{not json").unwrap();
        assert_eq!(Settings::load(&path).get("imap", "port"), Some(&json!(993)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_roundtrips_pretty() {
        let dir = temp_dir("save");
        let path = dir.join("data").join("config.json");
        let mut s = Settings::default();
        s.set("imap", "host", json!("imap.example.com"));
        s.set("imap", "user", json!("me@example.com"));
        s.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("{\n  \""));
        assert!(!text.ends_with('\n'));
        let back = Settings::load(&path);
        assert!(back.imap_ready());
        // Atomic save leaves no temp file behind, and the file that
        // holds the secrets is owner-only on Unix.
        let names: Vec<String> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["config.json".to_string()]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Overwriting an existing (looser) file tightens it too.
        s.save(&path).unwrap();
        assert!(Settings::load(&path).imap_ready());
        let _ = fs::remove_dir_all(&dir);
    }
}

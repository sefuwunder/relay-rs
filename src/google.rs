//! Google OAuth 2.0 + People API client for Relay's Google Contacts
//! import — port of `src/google.ts`. The user creates an OAuth client in
//! Google Cloud Console (type: Web application) with redirect URI
//! http://localhost:3006/api/google/callback and enables the People API.
//! Tokens live in gitignored data/config.json.
//!
//! Deviations: the TS fetch calls carry no timeout; here they cap at 30s
//! so a silent Google endpoint cannot pin a thread, and a transport
//! failure surfaces as a GoogleError with status 0 (the TS lets the raw
//! fetch error propagate; callers only read `.message` and `.status`).
//! Contact sorting approximates ICU `localeCompare` with a Latin
//! collation key (base letter, then accent, then case) — exact for the
//! Latin-script names in the test, approximate for other scripts.
//! Secrets travel only in form bodies / the Authorization header.

use crate::config::Settings;
use crate::fetch::{fetch, js_number, js_string_or_empty, js_truthy, url_search_params, Request};
use serde::Serialize;
use serde_json::Value;
use std::cmp::Ordering;

#[derive(Clone, Debug)]
pub struct GoogleError {
    pub status: i64,
    pub message: String,
}

impl std::fmt::Display for GoogleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for GoogleError {}

fn gerr<T>(status: i64, message: impl Into<String>) -> Result<T, GoogleError> {
    Err(GoogleError {
        status,
        message: message.into(),
    })
}

#[derive(Clone, Debug, Default)]
pub struct GoogleSettings {
    pub client_id: String,
    pub client_secret: String,
    pub access_token: String,
    pub refresh_token: String,
    /// epoch ms
    pub expires_at: f64,
    pub email: String,
}

impl GoogleSettings {
    pub fn from_settings(s: &Settings) -> GoogleSettings {
        GoogleSettings {
            client_id: s.string("google", "clientId").to_string(),
            client_secret: s.string("google", "clientSecret").to_string(),
            access_token: s.string("google", "accessToken").to_string(),
            refresh_token: s.string("google", "refreshToken").to_string(),
            expires_at: s
                .get("google", "expiresAt")
                .map(js_number)
                .unwrap_or(0.0),
            email: s.string("google", "email").to_string(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GContact {
    pub name: String,
    pub email: String,
    pub phone: String,
    pub photo: String,
}

/// The token endpoint's answer (only the fields Relay reads).
#[derive(Clone, Debug)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: Option<String>,
    /// Seconds; NaN when Google omitted it (JS: undefined * 1000).
    pub expires_in: f64,
}

const CONTACTS_SCOPE: &str = "https://www.googleapis.com/auth/contacts.readonly";
const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const PEOPLE_BASE: &str = "https://people.googleapis.com/v1";
const TIMEOUT_MS: u64 = 30_000;

pub fn google_auth_url(client_id: &str, redirect_uri: &str) -> String {
    let p = url_search_params(&[
        ("client_id", client_id),
        ("redirect_uri", redirect_uri),
        ("response_type", "code"),
        ("scope", CONTACTS_SCOPE),
        ("access_type", "offline"),
        ("prompt", "consent"),
    ]);
    format!("https://accounts.google.com/o/oauth2/v2/auth?{p}")
}

fn token_request(url: &str, body: &[(&str, &str)]) -> Result<Value, GoogleError> {
    let req = Request {
        method: "POST".to_string(),
        headers: vec![(
            "Content-Type".to_string(),
            "application/x-www-form-urlencoded".to_string(),
        )],
        body: Some(url_search_params(body).into_bytes()),
    };
    let res = fetch(url, &req, TIMEOUT_MS).map_err(|e| GoogleError {
        status: 0,
        message: e.message,
    })?;
    // res.json().catch(() => ({}))
    let j = res.json().unwrap_or_else(|| Value::Object(Default::default()));
    if !res.ok() {
        // j.error_description || j.error || res.status
        let pick = ["error_description", "error"]
            .iter()
            .find_map(|k| j.get(k).filter(|v| js_truthy(Some(v))));
        let detail = match pick {
            Some(v) => crate::fetch::js_string(v),
            None => res.status.to_string(),
        };
        return gerr(res.status as i64, format!("Google sign-in failed: {detail}"));
    }
    Ok(j)
}

fn token_response(j: &Value) -> Result<TokenResponse, GoogleError> {
    let access = j.get("access_token");
    if !js_truthy(access) {
        return gerr(0, "Google did not return an access token");
    }
    Ok(TokenResponse {
        access_token: crate::fetch::js_string(access.unwrap()),
        refresh_token: j
            .get("refresh_token")
            .filter(|v| js_truthy(Some(v)))
            .map(crate::fetch::js_string),
        expires_in: j.get("expires_in").map(js_number).unwrap_or(f64::NAN),
    })
}

fn exchange_code_at(
    url: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, GoogleError> {
    let j = token_request(
        url,
        &[
            ("code", code),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("redirect_uri", redirect_uri),
            ("grant_type", "authorization_code"),
        ],
    )?;
    token_response(&j)
}

pub fn exchange_code(
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, GoogleError> {
    exchange_code_at(TOKEN_URL, client_id, client_secret, code, redirect_uri)
}

fn refresh_access_token_at(
    url: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse, GoogleError> {
    let j = token_request(
        url,
        &[
            ("refresh_token", refresh_token),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("grant_type", "refresh_token"),
        ],
    )?;
    token_response(&j)
}

pub fn refresh_access_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse, GoogleError> {
    refresh_access_token_at(TOKEN_URL, client_id, client_secret, refresh_token)
}

fn people_get(
    base: &str,
    access_token: &str,
    path: &str,
    params: &[(&str, &str)],
) -> Result<Value, GoogleError> {
    let url = format!("{base}/{path}?{}", url_search_params(params));
    let req = Request::get().header("Authorization", &format!("Bearer {access_token}"));
    let res = fetch(&url, &req, TIMEOUT_MS).map_err(|e| GoogleError {
        status: 0,
        message: e.message,
    })?;
    let j = res.json().unwrap_or_else(|| Value::Object(Default::default()));
    if res.status == 401 || res.status == 403 {
        return gerr(
            res.status as i64,
            "Google rejected the connection — reconnect in Settings.",
        );
    }
    if !res.ok() {
        // j.error?.message || res.status
        let detail = match j
            .get("error")
            .and_then(|e| e.get("message"))
            .filter(|v| js_truthy(Some(v)))
        {
            Some(v) => crate::fetch::js_string(v),
            None => res.status.to_string(),
        };
        return gerr(
            res.status as i64,
            format!("Google Contacts error: {detail}"),
        );
    }
    Ok(j)
}

fn google_account_email_at(base: &str, access_token: &str) -> Result<String, GoogleError> {
    let j = people_get(
        base,
        access_token,
        "people/me",
        &[("personFields", "emailAddresses")],
    )?;
    // j.emailAddresses?.[0]?.value || ""
    let value = j
        .get("emailAddresses")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|e| e.get("value"));
    Ok(js_string_or_empty(value))
}

/// The Google account's own email address (for the "connected as" label).
pub fn google_account_email(access_token: &str) -> Result<String, GoogleError> {
    google_account_email_at(PEOPLE_BASE, access_token)
}

/// One People API field list (`names`, `emailAddresses`, …) as an array.
fn field_list<'a>(person: &'a Value, field: &str) -> &'a [Value] {
    person
        .get(field)
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or(&[])
}

fn is_primary(item: &Value) -> bool {
    js_truthy(item.get("metadata").and_then(|m| m.get("primary")))
}

/// `list?.find(primary)?.[field] || list?.[0]?.[field] || ""`
fn primary_or_first(list: &[Value], field: &str) -> String {
    let primary = list.iter().find(|i| is_primary(i));
    let v = primary
        .and_then(|i| i.get(field))
        .filter(|v| js_truthy(Some(v)))
        .or_else(|| list.first().and_then(|i| i.get(field)));
    js_string_or_empty(v)
}

fn list_google_contacts_at(
    base: &str,
    access_token: &str,
) -> Result<Vec<GContact>, GoogleError> {
    let mut out: Vec<GContact> = Vec::new();
    let mut page_token = String::new();
    for _page in 0..20 {
        let mut params: Vec<(&str, &str)> = vec![
            ("personFields", "names,emailAddresses,phoneNumbers,photos"),
            ("pageSize", "1000"),
        ];
        if !page_token.is_empty() {
            params.push(("pageToken", &page_token));
        }
        let j = people_get(base, access_token, "people/me/connections", &params)?;
        for p in field_list(&j, "connections") {
            let name = primary_or_first(field_list(p, "names"), "displayName");
            let email = primary_or_first(field_list(p, "emailAddresses"), "value");
            // primary canonicalForm || primary value || first
            // canonicalForm || first value || ""
            let phones = field_list(p, "phoneNumbers");
            let primary_phone = phones.iter().find(|i| is_primary(i));
            let phone_v = [
                primary_phone.and_then(|i| i.get("canonicalForm")),
                primary_phone.and_then(|i| i.get("value")),
                phones.first().and_then(|i| i.get("canonicalForm")),
                phones.first().and_then(|i| i.get("value")),
            ]
            .into_iter()
            .find(|v| js_truthy(*v))
            .flatten();
            let phone = js_string_or_empty(phone_v);
            if name.is_empty() && email.is_empty() {
                continue;
            }
            let photo = js_string_or_empty(
                field_list(p, "photos").first().and_then(|i| i.get("url")),
            );
            out.push(GContact {
                name,
                email,
                phone,
                photo,
            });
        }
        page_token = js_string_or_empty(j.get("nextPageToken"));
        if page_token.is_empty() {
            break;
        }
    }
    out.sort_by(|a, b| locale_compare(&a.name, &b.name));
    Ok(out)
}

/// All contacts: name, primary email, primary phone, photo. Paginates
/// fully (at most 20 pages of 1000).
pub fn list_google_contacts(access_token: &str) -> Result<Vec<GContact>, GoogleError> {
    list_google_contacts_at(PEOPLE_BASE, access_token)
}

// ---------- localeCompare approximation ----------

/// Collation key for one string: (primary, accents, case) per character,
/// compared level by level like ICU: base letters first ("emile" <
/// "Émile" < "zoe"), then accents, then case (lowercase first).
fn collation_key(s: &str) -> (Vec<char>, Vec<u8>, Vec<u8>) {
    let mut primary = Vec::new();
    let mut accents = Vec::new();
    let mut cases = Vec::new();
    for ch in s.chars() {
        // Combining marks: accent on the previous letter, no primary.
        if ('\u{300}'..='\u{36f}').contains(&ch) {
            if let Some(last) = accents.last_mut() {
                *last = 1;
            }
            continue;
        }
        let lower: Vec<char> = ch.to_lowercase().collect();
        let case = if ch.is_uppercase() { 1 } else { 0 };
        for lc in lower {
            let (folded, accent) = fold_latin(lc);
            for f in folded.chars() {
                primary.push(f);
                accents.push(accent);
                cases.push(case);
            }
        }
    }
    (primary, accents, cases)
}

/// Latin letter -> (base letters, is-accented-variant). Non-Latin and
/// plain ASCII pass through unaccented.
fn fold_latin(c: char) -> (String, u8) {
    let base = match c {
        'à'..='å' | 'ā' | 'ă' | 'ą' | 'ǎ' | 'ȁ' | 'ȃ' | 'ạ' | 'ả' | 'ấ' | 'ầ' | 'ẩ' | 'ẫ'
        | 'ậ' | 'ắ' | 'ằ' | 'ẳ' | 'ẵ' | 'ặ' => "a",
        'æ' | 'ǽ' | 'ǣ' => "ae",
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' | 'ð' => "d",
        'è'..='ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' | 'ȅ' | 'ȇ' | 'ẹ' | 'ẻ' | 'ẽ' | 'ế' | 'ề'
        | 'ể' | 'ễ' | 'ệ' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' | 'ḥ' => "h",
        'ì'..='ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' | 'ǐ' | 'ȉ' | 'ȋ' | 'ị' | 'ỉ' => "i",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŋ' => "n",
        'ò'..='ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'ǒ' | 'ȍ' | 'ȏ' | 'ọ' | 'ỏ' | 'ố' | 'ồ' | 'ổ'
        | 'ỗ' | 'ộ' | 'ớ' | 'ờ' | 'ở' | 'ỡ' | 'ợ' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' | 'ȑ' | 'ȓ' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ș' => "s",
        'ß' => "ss",
        'ţ' | 'ť' | 'ŧ' | 'ț' => "t",
        'þ' => "th",
        'ù'..='ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' | 'ǔ' | 'ȕ' | 'ȗ' | 'ụ' | 'ủ' | 'ứ'
        | 'ừ' | 'ử' | 'ữ' | 'ự' => "u",
        'ý' | 'ÿ' | 'ŷ' | 'ỳ' | 'ỵ' | 'ỷ' | 'ỹ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        _ => return (c.to_string(), 0),
    };
    (base.to_string(), 1)
}

/// `a.localeCompare(b)` (default locale) approximation; see module doc.
pub(crate) fn locale_compare(a: &str, b: &str) -> Ordering {
    let (pa, aa, ca) = collation_key(a);
    let (pb, ab, cb) = collation_key(b);
    pa.cmp(&pb)
        .then_with(|| aa.cmp(&ab))
        .then_with(|| ca.cmp(&cb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    #[test]
    fn auth_url_shape() {
        assert_eq!(
            google_auth_url("cid.apps.googleusercontent.com", "http://localhost:3006/api/google/callback"),
            "https://accounts.google.com/o/oauth2/v2/auth?client_id=cid.apps.googleusercontent.com\
             &redirect_uri=http%3A%2F%2Flocalhost%3A3006%2Fapi%2Fgoogle%2Fcallback\
             &response_type=code&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcontacts.readonly\
             &access_type=offline&prompt=consent"
        );
    }

    #[test]
    fn locale_compare_matches_icu_sample() {
        // Sorted with Bun's localeCompare (default locale), 2026-12-24.
        let expected = [
            "10", "2", "a b", "a-b", "ab", "aesop", "Æsop", "alvaro", "Álvaro", "apple",
            "Apple", "asa", "Åsa", "banana", "Banana", "chloe", "Chloë", "dorde", "Đorđe",
            "emile", "Émile", "lukasz", "Łukasz", "nono", "Ñoño", "oeuvre", "Œuvre", "oyvind",
            "Øyvind", "ss", "ß", "Ubel", "Übel", "Zoe",
        ];
        let mut shuffled: Vec<&str> = expected.iter().rev().copied().collect();
        shuffled.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(shuffled, expected);
    }

    /// Stub Google: token endpoint + People API on one port.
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
                    let bad_token = request.contains("Bearer bad");
                    seen.lock().unwrap().push(request);
                    let (status, body): (u16, String) = if target.starts_with("/token") {
                        if target.contains("fail") {
                            (400, r#"{"error":"invalid_grant","error_description":"Bad code"}"#.to_string())
                        } else {
                            (200, r#"{"access_token":"at1","refresh_token":"rt1","expires_in":3599}"#.to_string())
                        }
                    } else if bad_token {
                        (401, r#"{"error":{"message":"Invalid Credentials"}}"#.to_string())
                    } else if target.starts_with("/v1/people/me/connections") {
                        if target.contains("pageToken=p2") {
                            (200, PAGE2.to_string())
                        } else {
                            (200, PAGE1.to_string())
                        }
                    } else if target.starts_with("/v1/people/me") {
                        (200, r#"{"emailAddresses":[{"value":"you@example.com"}]}"#.to_string())
                    } else {
                        (500, r#"{"error":{"message":"backend exploded"}}"#.to_string())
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

    const PAGE1: &str = r#"{"connections":[
        {"names":[{"displayName":"Zoe Zed"},{"displayName":"Zoe Primary","metadata":{"primary":true}}],
         "emailAddresses":[{"value":"zoe@x.example"}],
         "phoneNumbers":[{"value":"555-0100"},{"value":"555-0199","canonicalForm":"+15550199","metadata":{"primary":true}}],
         "photos":[{"url":"https://example.com/zoe.jpg"}]},
        {"names":[],"emailAddresses":[]},
        {"emailAddresses":[{"value":"noname@x.example"}]}
    ],"nextPageToken":"p2"}"#;
    const PAGE2: &str = r#"{"connections":[
        {"names":[{"displayName":"Émile Aardvark"}],
         "emailAddresses":[{"value":"emile@x.example","metadata":{"primary":true}},{"value":"other@x.example"}],
         "phoneNumbers":[{"value":"(555) 010-1234"}]}
    ]}"#;

    #[test]
    fn token_exchange_and_refresh() {
        let (base, seen) = stub_server();
        let t = exchange_code_at(
            &format!("{base}/token"),
            "cid",
            "secret",
            "code 1",
            "http://localhost:3006/api/google/callback",
        )
        .unwrap();
        assert_eq!(t.access_token, "at1");
        assert_eq!(t.refresh_token.as_deref(), Some("rt1"));
        assert_eq!(t.expires_in, 3599.0);
        {
            let seen = seen.lock().unwrap();
            let req = &seen[0];
            assert!(req.starts_with("POST /token "), "{req}");
            assert!(
                req.contains("Content-Type: application/x-www-form-urlencoded"),
                "{req}"
            );
            assert!(
                req.ends_with(
                    "code=code+1&client_id=cid&client_secret=secret\
                     &redirect_uri=http%3A%2F%2Flocalhost%3A3006%2Fapi%2Fgoogle%2Fcallback\
                     &grant_type=authorization_code"
                ),
                "{req}"
            );
        }
        let t = refresh_access_token_at(&format!("{base}/token"), "cid", "secret", "rt1").unwrap();
        assert_eq!(t.access_token, "at1");
        // Error: error_description beats error; status carried.
        let err = exchange_code_at(&format!("{base}/token?fail"), "cid", "s", "c", "r").unwrap_err();
        assert_eq!(err.status, 400);
        assert_eq!(err.message, "Google sign-in failed: Bad code");
    }

    #[test]
    fn people_email_and_contacts() {
        let (base, seen) = stub_server();
        let people = format!("{base}/v1");
        assert_eq!(
            google_account_email_at(&people, "at1").unwrap(),
            "you@example.com"
        );
        let contacts = list_google_contacts_at(&people, "at1").unwrap();
        // Pagination followed; nameless+emailless dropped; sorted by
        // localeCompare ("" name first, then Émile, then Zoe).
        assert_eq!(contacts.len(), 3);
        assert_eq!(contacts[0].name, "");
        assert_eq!(contacts[0].email, "noname@x.example");
        assert_eq!(contacts[1].name, "Émile Aardvark");
        assert_eq!(contacts[1].email, "emile@x.example");
        assert_eq!(contacts[1].phone, "(555) 010-1234");
        assert_eq!(contacts[2].name, "Zoe Primary");
        assert_eq!(contacts[2].phone, "+15550199");
        assert_eq!(contacts[2].photo, "https://example.com/zoe.jpg");
        {
            let seen = seen.lock().unwrap();
            assert!(
                seen.iter().any(|r| r.starts_with(
                    "GET /v1/people/me/connections?personFields=names%2CemailAddresses%2CphoneNumbers%2Cphotos&pageSize=1000&pageToken=p2 "
                )),
                "{seen:?}"
            );
            assert!(seen.iter().all(|r| r.contains("Authorization: Bearer at1")));
        }
        // 401 -> reconnect message, status carried.
        let err = list_google_contacts_at(&people, "bad").unwrap_err();
        assert_eq!(err.status, 401);
        assert_eq!(
            err.message,
            "Google rejected the connection — reconnect in Settings."
        );
    }
}

//! Unit 13 parity pass: black-box checks against the real binaries.
//!
//! The per-module unit tests port the Bun `tests/*-check.ts` scenarios
//! in-process; this file covers what they cannot: the shipped
//! `relay-rs` binary booting in a fresh directory (creating `./data`,
//! serving the copied `public/` byte-for-byte), a full message path
//! over real sockets against stubbed SMTP / Matrix / agent backends
//! (including inbound Matrix through the binary's own poll loop),
//! restart persistence against the same `data/relay.db` (the cutover
//! contract), and the `ninep-server` binary reading that same DB.
//!
//! No real accounts, no live data directory: everything runs in a
//! temp dir with fake credentials.

use relay_rs::ninep::NinePClient;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "relay-rs-parity-{}-{tag}-{nanos}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

/// Copy the repo's real frontend into the fixture, exactly as a
/// cutover directory would hold it.
fn copy_public(root: &Path) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("public");
    let dst = root.join("public");
    fs::create_dir_all(&dst).unwrap();
    for entry in fs::read_dir(&src).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dst.join(entry.file_name())).unwrap();
    }
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Spawn relay-rs in `root` on an ephemeral port; returns the guard
/// and the port parsed from its startup line.
fn spawn_relay(root: &Path) -> (ChildGuard, u16) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_relay-rs"))
        .current_dir(root)
        .env("PORT", "0")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn relay-rs");
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        return;
                    }
                }
                Err(_) => return,
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let line = rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("relay-rs startup line");
        if let Some(port) = line
            .strip_prefix("relay listening on http://localhost:")
            .and_then(|p| p.trim().parse::<u16>().ok())
        {
            return (ChildGuard(child), port);
        }
    }
}

fn http(port: u16, method: &str, path: &str, ctype: &str, body: &[u8]) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(req.as_bytes()).unwrap();
    stream.write_all(body).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("response headers");
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let status: u16 = head
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (status, raw[split + 4..].to_vec())
}

fn http_json(port: u16, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let bytes = body.map(|b| b.to_string().into_bytes()).unwrap_or_default();
    let (status, raw) = http(port, method, path, "application/json", &bytes);
    let v = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (status, v)
}

/// Read one HTTP request (headers + Content-Length body) off a stub
/// socket; returns the whole request as text.
fn read_request(sock: &mut TcpStream) -> String {
    sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let head_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
        if let Some(end) = head_end {
            let head = String::from_utf8_lossy(&buf[..end]).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                break;
            }
        }
        match sock.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).to_string()
}

fn reply_json(sock: &mut TcpStream, body: &str) {
    let _ = sock.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    );
}

/// Stub SMTP (plain, no auth): captures (RCPT lines, DATA) per conn.
fn smtp_stub() -> (u16, mpsc::Receiver<(Vec<String>, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { return };
            let tx = tx.clone();
            std::thread::spawn(move || {
                sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
                let mut reader = BufReader::new(sock.try_clone().unwrap());
                let mut writer = sock;
                let _ = writer.write_all(b"220 stub ESMTP ready\r\n");
                let mut rcpts = Vec::new();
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
                            let _ = writer.write_all(b"250 queued\r\n");
                        } else {
                            data.push_str(&line);
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("QUIT") {
                        let _ = writer.write_all(b"221 bye\r\n");
                        break;
                    } else if upper.starts_with("EHLO") {
                        let _ = writer.write_all(b"250 stub greets you\r\n");
                    } else if upper.starts_with("RCPT") {
                        rcpts.push(line.trim().to_string());
                        let _ = writer.write_all(b"250 ok\r\n");
                    } else if upper.starts_with("DATA") {
                        let _ = writer.write_all(b"354 go ahead\r\n");
                        in_data = true;
                    } else {
                        let _ = writer.write_all(b"250 ok\r\n");
                    }
                }
                let _ = tx.send((rcpts, data));
            });
        }
    });
    (port, rx)
}

/// Stub Matrix homeserver: send captures go to the channel; /sync
/// first answers empty (the poll loop's token-seeding sync), then
/// keeps offering one inbound event in Ada's room until dedupe
/// swallows the repeats.
fn matrix_stub() -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut syncs = 0u32;
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let req = read_request(&mut sock);
            if req.contains("/sync") {
                syncs += 1;
                if syncs == 1 {
                    reply_json(&mut sock, r#"{"next_batch":"s1","rooms":{"join":{}}}"#);
                } else {
                    reply_json(
                        &mut sock,
                        r#"{"next_batch":"s2","rooms":{"join":{"!ada:example.org":{"timeline":{"events":[{"type":"m.room.message","event_id":"$in1:example.org","sender":"@ada:example.org","origin_server_ts":1893456000000,"content":{"msgtype":"m.text","body":"inbound matrix hello"}}]}}}}}"#,
                    );
                }
            } else if req.starts_with("PUT ") {
                let _ = tx.send(req);
                reply_json(&mut sock, r#"{"event_id":"$ev1:example.org"}"#);
            } else {
                reply_json(&mut sock, "{}");
            }
        }
    });
    (port, rx)
}

/// Stub agent endpoint: captures requests, replies with fixed text.
fn agent_stub() -> (u16, mpsc::Receiver<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let req = read_request(&mut sock);
            let _ = tx.send(req);
            reply_json(&mut sock, r#"{"text":"agent says hi"}"#);
        }
    });
    (port, rx)
}

#[test]
fn binary_end_to_end_and_restart_persistence() {
    let root = temp_root("e2e");
    copy_public(&root);
    let (smtp_port, smtp_rx) = smtp_stub();
    let (matrix_port, matrix_rx) = matrix_stub();
    let (agent_port, agent_rx) = agent_stub();

    // Settings exactly as a cutover data dir would carry them; the
    // binary must create relay.db itself (data/ exists only for the
    // config written here).
    let data = root.join("data");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("config.json"),
        json!({
            "smtp": { "host": "127.0.0.1", "port": smtp_port, "secure": "none",
                      "user": "", "pass": "", "from": "me@example.com", "fromName": "" },
            "imap": { "host": "", "port": 993, "user": "", "pass": "", "notes_folder": "Notes" },
            "matrix": { "homeserver": format!("http://127.0.0.1:{matrix_port}"),
                        "token": "fake-token", "userId": "@you:example.org" },
            "google": { "clientId": "", "clientSecret": "", "accessToken": "",
                        "refreshToken": "", "expiresAt": 0, "email": "" },
            "calendar": { "feedUrl": "", "lastSyncAt": "" }
        })
        .to_string(),
    )
    .unwrap();

    let (relay, port) = spawn_relay(&root);

    // Frontend served byte-for-byte; status shape + readiness.
    let (st, body) = http(port, "GET", "/", "text/plain", b"");
    assert_eq!(st, 200);
    assert_eq!(body, fs::read(root.join("public/index.html")).unwrap());
    let (st, body) = http(port, "GET", "/app.js", "text/plain", b"");
    assert_eq!(st, 200);
    assert_eq!(body, fs::read(root.join("public/app.js")).unwrap());
    let (st, v) = http_json(port, "GET", "/api/status", None);
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["smtp"], true);
    assert_eq!(v["matrix"], true);
    assert_eq!(v["imap"], false);
    assert_eq!(v["contacts"], 0);
    assert_eq!(v["maxPeople"], 8);

    // Settings stay presence-only over the wire.
    let (st, raw) = http(port, "GET", "/api/settings", "application/json", b"");
    assert_eq!(st, 200);
    let text = String::from_utf8_lossy(&raw);
    assert!(!text.contains("fake-token"), "secret leaked: {text}");
    let v: Value = serde_json::from_slice(&raw).unwrap();
    assert_eq!(v["matrix"]["hasToken"], true);

    // Contacts: a person (email + Matrix room) and an AI agent.
    let (st, v) = http_json(
        port,
        "POST",
        "/api/contacts",
        Some(json!({ "name": "Ada", "email": "ada@example.com",
                     "matrix_room_id": "!ada:example.org" })),
    );
    assert_eq!(st, 201, "{v}");
    let ada_id = v["contact"]["id"].as_str().unwrap().to_string();
    let (st, v) = http_json(
        port,
        "POST",
        "/api/contacts",
        Some(json!({ "name": "Bot", "kind": "agent",
                     "agent_url": format!("http://127.0.0.1:{agent_port}/chat"),
                     "agent_secret": "fake-secret" })),
    );
    assert_eq!(st, 201, "{v}");

    let (st, v) = http_json(port, "GET", "/api/contacts", None);
    assert_eq!(st, 200, "{v}");
    let contacts = v["contacts"].as_array().unwrap();
    assert_eq!(contacts.len(), 2);
    let conv_of = |name: &str| {
        contacts.iter().find(|c| c["name"] == name).unwrap()["conversation_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let ada_conv = conv_of("Ada");
    let bot_conv = conv_of("Bot");

    // Email send over real SMTP.
    let (st, v) = http_json(
        port,
        "POST",
        &format!("/api/conversations/{ada_conv}/messages"),
        Some(json!({ "channel": "email", "body": "hello ada" })),
    );
    assert_eq!(st, 201, "{v}");
    assert_eq!(v["message"]["status"], "sent");
    let (rcpts, mail) = smtp_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("smtp capture");
    assert_eq!(rcpts, vec!["RCPT TO:<ada@example.com>".to_string()]);
    assert!(mail.contains("hello ada"), "{mail}");

    // Multipart email with an attachment, then download it back.
    let boundary = "----parityboundary";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"channel\"\r\n\r\nemail\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"body\"\r\n\r\nsee attached\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"files\"; filename=\"note.txt\"\r\nContent-Type: text/plain\r\n\r\nfile-bytes\r\n\
             --{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let (st, raw) = http(
        port,
        "POST",
        &format!("/api/conversations/{ada_conv}/messages"),
        &format!("multipart/form-data; boundary={boundary}"),
        &body,
    );
    assert_eq!(st, 201, "{}", String::from_utf8_lossy(&raw));
    let v: Value = serde_json::from_slice(&raw).unwrap();
    let att_id = v["message"]["attachments"][0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_rcpts, mail) = smtp_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("smtp multipart capture");
    assert!(mail.contains("note.txt"), "{mail}");
    let (st, raw) = http(
        port,
        "GET",
        &format!("/api/attachments/{att_id}"),
        "application/json",
        b"",
    );
    assert_eq!(st, 200);
    assert_eq!(raw, b"file-bytes");

    // Matrix send against the stub homeserver.
    let (st, v) = http_json(
        port,
        "POST",
        &format!("/api/conversations/{ada_conv}/messages"),
        Some(json!({ "channel": "matrix", "body": "matrix hi" })),
    );
    assert_eq!(st, 201, "{v}");
    assert_eq!(v["message"]["external_id"], "matrix:$ev1:example.org");
    let req = matrix_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("matrix capture");
    assert!(
        req.starts_with("PUT /_matrix/client/v3/rooms/!ada%3Aexample.org/send/m.room.message/"),
        "{req}"
    );
    assert!(req.contains("matrix hi"), "{req}");

    // Agent send/reply round-trip.
    let (st, v) = http_json(
        port,
        "POST",
        &format!("/api/conversations/{bot_conv}/messages"),
        Some(json!({ "channel": "agent", "body": "hello bot" })),
    );
    assert_eq!(st, 201, "{v}");
    let req = agent_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("agent capture");
    assert!(req.contains("hello bot"), "{req}");
    assert!(
        req.contains(&format!("\"session\":\"relay:{bot_conv}\"")),
        "{req}"
    );
    let (st, v) = http_json(
        port,
        "GET",
        &format!("/api/conversations/{bot_conv}/messages"),
        None,
    );
    assert_eq!(st, 200, "{v}");
    let bodies: Vec<&str> = v["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["body"].as_str().unwrap())
        .collect();
    assert_eq!(bodies, ["hello bot", "agent says hi"]);

    // Inbound Matrix through the binary's own poll loop (first sync
    // seeds the token, later syncs offer the event; dedupe keeps it
    // to one copy however many syncs repeat it).
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let (st, v) = http_json(
            port,
            "GET",
            &format!("/api/conversations/{ada_conv}/messages"),
            None,
        );
        assert_eq!(st, 200, "{v}");
        let msgs = v["messages"].as_array().unwrap();
        let inbound: Vec<&Value> = msgs
            .iter()
            .filter(|m| m["body"] == "inbound matrix hello")
            .collect();
        if !inbound.is_empty() {
            assert_eq!(inbound.len(), 1, "inbound imported more than once");
            assert_eq!(inbound[0]["direction"], "in");
            assert_eq!(msgs.len(), 4, "{v}");
            break;
        }
        assert!(
            Instant::now() < deadline,
            "inbound matrix message never arrived: {v}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }

    // Restart against the same data dir: the cutover contract. Same
    // contacts, same thread, no duplicate inbound on re-sync.
    drop(relay);
    let (relay, port) = spawn_relay(&root);
    let (st, v) = http_json(port, "GET", "/api/status", None);
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["contacts"], 2);
    let (st, v) = http_json(
        port,
        "GET",
        &format!("/api/conversations/{ada_conv}/messages"),
        None,
    );
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["messages"].as_array().unwrap().len(), 4, "{v}");
    drop(relay);

    // The ninep-server binary reads the same DB, read-only.
    let ninep_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let mut ninep_cmd = Command::new(env!("CARGO_BIN_EXE_ninep-server"));
    ninep_cmd
        .env("RELAY_DATA_DIR", &data)
        .env("NINEP_PORT", ninep_port.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut ninep_child = ninep_cmd.spawn().expect("spawn ninep-server");
    let ninep_stderr = ninep_child.stderr.take().unwrap();
    let ninep_log = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    {
        let log = std::sync::Arc::clone(&ninep_log);
        std::thread::spawn(move || {
            for line in BufReader::new(ninep_stderr).lines() {
                let Ok(line) = line else { return };
                log.lock().unwrap().push_str(&format!("{line}\n"));
            }
        });
    }
    let mut _ninep = ChildGuard(ninep_child);
    let mut client = NinePClient::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match client.connect("127.0.0.1", ninep_port) {
            Ok(()) => break,
            Err(e) => {
                assert!(
                    Instant::now() < deadline,
                    "ninep-server never came up on {ninep_port}: {e}; status {:?}; stderr: {}",
                    _ninep.0.try_wait(),
                    ninep_log.lock().unwrap()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }
    }
    let mut names: Vec<String> = client
        .list_dir("/contacts")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names.contains(&ada_id), "{names:?}");
    assert_eq!(
        client
            .read_file(&format!("/contacts/{ada_id}/name"))
            .unwrap(),
        "Ada"
    );
    // A DM conversation row carries no name; the member list does.
    assert_eq!(
        client
            .read_file(&format!("/threads/{ada_conv}/is_group"))
            .unwrap(),
        "0"
    );
    assert!(client
        .read_file(&format!("/threads/{ada_conv}/member_names"))
        .unwrap()
        .contains("Ada"));
    assert_eq!(
        client
            .write_file(&format!("/threads/{ada_conv}/is_group"), "1")
            .unwrap_err(),
        "permission denied"
    );
    client.close();

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn binary_fresh_directory_and_bad_port() {
    // No data/ at all: boot creates it and answers status.
    let root = temp_root("fresh");
    copy_public(&root);
    let (relay, port) = spawn_relay(&root);
    let (st, v) = http_json(port, "GET", "/api/status", None);
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["contacts"], 0);
    assert!(root.join("data/relay.db").exists());
    drop(relay);

    // A non-numeric PORT is a startup error, not a silent default.
    let out = Command::new(env!("CARGO_BIN_EXE_relay-rs"))
        .current_dir(&root)
        .env("PORT", "not-a-port")
        .output()
        .expect("run relay-rs with bad PORT");
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("relay:"), "{stderr}");

    let _ = fs::remove_dir_all(&root);
}

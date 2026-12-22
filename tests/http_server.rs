//! End-to-end scaffold checks over a real socket: status, static files,
//! SPA fallback, API 404, HEAD, keep-alive, chunked request bodies.

use relay_rs::app::{handle, AppState};
use relay_rs::config::Settings;
use relay_rs::http::handle_connection;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

fn fixture() -> (PathBuf, u16) {
    let root = std::env::temp_dir().join(format!("relay-rs-http-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let public = root.join("public");
    let data = root.join("data");
    fs::create_dir_all(&public).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(public.join("index.html"), "<html>relay</html>").unwrap();
    fs::write(public.join("app.js"), "console.log(1)").unwrap();
    // Configured SMTP (fake values) so readiness flags show true.
    fs::write(
        data.join("config.json"),
        r#"{"smtp": {"host": "mail.example.com", "from": "me@example.com"}}"#,
    )
    .unwrap();
    let settings = Settings::load(&data.join("config.json"));
    let state = Arc::new(AppState::new(public, data, settings));

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            if let Ok(stream) = stream {
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    handle_connection(stream, |req| handle(&state, req));
                });
            }
        }
    });
    (root, port)
}

fn raw(port: u16, request: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut out = String::new();
    // Requests below ask for Connection: close, so read_to_string ends.
    stream.read_to_string(&mut out).unwrap();
    out
}

#[test]
fn scaffold_over_socket() {
    let (root, port) = fixture();

    let resp = raw(
        port,
        "GET /api/status HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.starts_with("HTTP/1.1 200 OK\r\n"), "{resp}");
    assert!(
        resp.contains("Content-Type: application/json\r\n"),
        "{resp}"
    );
    assert!(resp.contains("\"smtp\":true"), "{resp}");
    assert!(resp.contains("\"contacts\":0"), "{resp}");
    assert!(resp.contains("\"maxPeople\":8"), "{resp}");

    let resp = raw(
        port,
        "GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.contains("Content-Type: text/html\r\n"), "{resp}");
    assert!(resp.contains("Cache-Control: no-cache\r\n"), "{resp}");
    assert!(resp.ends_with("<html>relay</html>"), "{resp}");

    let resp = raw(
        port,
        "GET /some/spa/route HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.ends_with("<html>relay</html>"), "{resp}");

    let resp = raw(
        port,
        "GET /api/nope HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.starts_with("HTTP/1.1 404 Not Found\r\n"), "{resp}");
    assert!(resp.ends_with("{\"error\":\"not found\"}"), "{resp}");

    // Traversal resolves like new URL() and never reaches data/config.json.
    let resp = raw(
        port,
        "GET /../data/config.json HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(!resp.contains("mail.example.com"), "{resp}");
    assert!(resp.ends_with("<html>relay</html>"), "{resp}");

    // HEAD: GET headers, no body.
    let resp = raw(
        port,
        "HEAD /app.js HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    );
    assert!(resp.contains("Content-Length: 14\r\n"), "{resp}");
    assert!(!resp.contains("console.log"), "{resp}");

    // Chunked body is consumed; unknown API route still 404s cleanly.
    let resp = raw(
        port,
        "POST /api/nope HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    );
    assert!(resp.starts_with("HTTP/1.1 404"), "{resp}");

    // Keep-alive: two requests on one connection.
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(b"GET /api/status HTTP/1.1\r\nHost: x\r\n\r\n")
        .unwrap();
    let mut buf = [0u8; 4096];
    let mut first = String::new();
    while !first.contains("\"maxPeople\"") {
        let n = stream.read(&mut buf).unwrap();
        assert!(n > 0);
        first.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
    stream
        .write_all(b"GET /app.js HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .unwrap();
    let mut second = String::new();
    stream.read_to_string(&mut second).unwrap();
    assert!(second.contains("console.log(1)"), "{second}");

    let _ = fs::remove_dir_all(&root);
}

// Relay — small-group unified messaging: email, SMS (Google Voice
// gateways), Matrix. Rust port of the Bun app (drop-in: same port 3006,
// same REST API, same ./data/relay.db + config.json, same public/).
// Private data lives in gitignored ./data and is never pushed.

use relay_rs::app::{handle, AppState};
use relay_rs::commitments::sweep_expired_suggestions;
use relay_rs::config::{parse_port, Settings};
use relay_rs::db::Db;
use relay_rs::http::{handle_connection, ConnectionLimiter};
use relay_rs::server::{boot_sweeps, start_pollers};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let port = match parse_port(std::env::var("PORT").ok().as_deref()) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("relay: {e}");
            std::process::exit(1);
        }
    };
    // Same relative layout as the Bun server: ./data, ./public from cwd.
    let data_dir = PathBuf::from("./data");
    let public_dir = PathBuf::from("./public");
    // openDb("./data/relay.db") then bootSettings(), as in server.ts.
    let db = match Db::open(&data_dir.join("relay.db")) {
        Ok(db) => db,
        Err(e) => {
            eprintln!("relay: cannot open ./data/relay.db: {e}");
            std::process::exit(1);
        }
    };
    let settings = Settings::load(&data_dir.join("config.json"));
    let state = Arc::new(AppState::new(public_dir, data_dir, settings).with_db(db));
    // Boot repair sweeps (GV footer scrub, truncated-body/Message-ID
    // repair, quote-strip) run before serving, as in server.ts. They
    // are idempotent repairs, so a panic in one must not stop the
    // server from coming up at all.
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| boot_sweeps(&state))).is_err() {
        eprintln!("relay: boot sweeps panicked; serving anyway");
    }

    let listener = match TcpListener::bind(("0.0.0.0", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("relay: cannot listen on port {port}: {e}");
            std::process::exit(1);
        }
    };
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    start_pollers(Arc::clone(&state));
    // Suggestions older than 7 days never come back after a restart.
    if let Some(db) = state.db.as_deref() {
        if let Err(e) = sweep_expired_suggestions(db) {
            eprintln!("suggestion sweep failed: {e}");
        }
    }
    println!("relay listening on http://localhost:{actual}");

    // Thread per connection, bounded: a connection flood drops at
    // the cap instead of exhausting threads/file descriptors.
    let limiter = Arc::new(ConnectionLimiter::new(256));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let Some(permit) = limiter.try_acquire() else {
                    eprintln!("relay: connection cap reached; dropping");
                    continue;
                };
                let state = Arc::clone(&state);
                std::thread::spawn(move || {
                    let _permit = permit;
                    handle_connection(stream, |req| handle(&state, req));
                });
            }
            Err(e) => eprintln!("relay: accept failed: {e}"),
        }
    }
}

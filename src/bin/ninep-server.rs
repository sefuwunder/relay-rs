// ninep-server — Relay as a read-only 9P2000 tree (port of
// src/ninep-server.ts's main). Loopback only, no authentication.
//
//   RELAY_DATA_DIR (default: <repo>/data, resolved from this binary's
//     location the way the TS resolves it from src/) — relay.db here.
//   NINEP_PORT (default 9006)

use relay_rs::config::parse_port;
use relay_rs::ninep_server::start_relay_ninep;
use std::path::PathBuf;

fn main() {
    let data_dir = match std::env::var("RELAY_DATA_DIR") {
        Ok(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => {
            // <repo>/target/release/ninep-server -> <repo>/data. If the
            // binary was copied elsewhere, set RELAY_DATA_DIR.
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("ninep-server"));
            let mut dir = exe;
            dir.pop(); // binary name
            dir.pop(); // release/ (or debug/)
            dir.pop(); // target/
            dir.join("data")
        }
    };
    // Number(process.env.NINEP_PORT || 9006)
    let port = match std::env::var("NINEP_PORT") {
        Ok(raw) if !raw.is_empty() => match parse_port(Some(&raw)) {
            Ok(p) => p,
            Err(e) => {
                eprintln!(
                    "relay 9P: {}",
                    e.replace("invalid PORT", "invalid NINEP_PORT")
                );
                std::process::exit(1);
            }
        },
        _ => 9006,
    };
    let db_path = data_dir.join("relay.db");
    match start_relay_ninep(&db_path, port, None) {
        Ok(_server) => {
            println!(
                "relay 9P (read-only) on 127.0.0.1:{port} db {}",
                db_path.display()
            );
            loop {
                std::thread::park();
            }
        }
        Err(e) => {
            eprintln!("relay 9P: {e}");
            std::process::exit(1);
        }
    }
}

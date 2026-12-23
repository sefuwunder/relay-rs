# relay-rs

Rust port of [Relay](../relay/) — a small-group unified messaging app
(email, SMS via Google Voice email gateways, and Matrix) for an inner
circle of up to **8 people**, up to **8 per group**, in a glossy iOS-style
UI.

The port is a **drop-in replacement** for the Bun app: same port (3006,
`PORT` env overrides), same REST API, same SQLite schema and file
(`./data/relay.db`), same `./data/config.json` settings, and the frontend
in `public/` copied unchanged. Cutover is stop Bun, start relay-rs against
the same data directory; rollback is the reverse. No data migration.

Minimal crates only — `rusqlite` (bundled), `rustls` + `webpki-roots`,
`serde` + `serde_json`. HTTP, MIME, iCal, dates, and 9P are hand-rolled.

## Run

```sh
export CARGO_HOME="$HOME/workspace/.cargo" RUSTUP_HOME="$HOME/workspace/.rustup" PATH="$HOME/workspace/.cargo/bin:$PATH"
cargo build --release
./target/release/relay-rs   # http://localhost:3006
```

Run it from the directory holding `public/` and `data/` (paths are
relative to the working directory, exactly like the Bun server).
`PORT=3007 ./target/release/relay-rs` listens elsewhere.

Contacts, messages, and credentials live in gitignored `./data/`
(`relay.db`, `config.json`, `attachments/`) — never pushed. Settings
secrets are never logged or returned by the API (presence-only reporting).

## Port status

Porting in units against the Bun source as the behavioral spec (error
strings, status codes, JSON fields, caps, and heuristics carry over
verbatim):

- [x] 1. Scaffold: Cargo project, hand-rolled HTTP/1.1 skeleton, static
  `public/` serving + SPA fallback, `GET /api/status`, env/config parity
- [x] 2. `db.rs` — schema + migrations parity (14 tables), contacts /
  staged / conversations / messages / attachments / appointments / kv
- [x] 3. `dates.rs` + `ical.rs` + `calfeed.rs` — fuzzy date parser /
  meeting + affirmation detection, ICS build/parse + RRULE expansion,
  calendar-feed fetch (same-scheme redirects, 15s / 5 MB caps) with
  contact matching and import preview; `tz.rs` reads the system
  zoneinfo database for local + `TZID=` wall times
- [ ] 4. `commitments.rs` + `nudges.rs`
- [ ] 5. `smtp.rs`
- [ ] 6. `imap.rs` core (connect, fetch, MIME parse, GV stripping)
- [ ] 7. `imap.rs` rest (attachments, Sent scan, GV thread lookup)
- [ ] 8. `matrix.rs` + `google.rs`
- [ ] 9. Server routes I (contacts, conversations, messages, groups)
- [ ] 10. Server routes II (files, appointments/diary, calendar sync)
- [ ] 11. Server routes III (commitments/settings APIs, poll loops)
- [ ] 12. `ninep.rs` + `ninep-server.rs` (read-only 9P, port 9006)
- [ ] 13. Parity pass (TS test checks ported, stubbed backends)
- [ ] 14. Hardening + cutover doc

Until the port completes, the Bun app remains the one to run; relay-rs
only answers `/api/status` (counting contacts in the real DB, which
it opens and migrates at boot) and serves the frontend shell.

## Tests

```sh
cargo test
```

Unit tests cover config merge/readiness, URL normalization, and static /
SPA / 404 dispatch; an integration test drives the server over a real
socket (status, static, traversal, HEAD, chunked bodies, keep-alive).
Tests use fixtures only — never a live `data/` directory or real
mail/Matrix accounts.

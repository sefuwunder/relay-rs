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
`PORT=3007 ./target/release/relay-rs` listens elsewhere. The read-only
9P tree is the second binary: `./target/release/ninep-server` on
loopback port 9006 (`NINEP_PORT`, `RELAY_DATA_DIR` override).

Contacts, messages, and credentials live in gitignored `./data/`
(`relay.db`, `config.json`, `attachments/`) — never pushed. Settings
secrets are never logged or returned by the API (presence-only
reporting), and `config.json` is saved atomically with mode 0600.

## Cutover from the Bun app

The two servers share the data directory format exactly — same
`data/relay.db` (schema, WAL), same `data/config.json`, same
`data/attachments/` — so cutover is a process swap, no migration:

1. Build: `cargo build --release` (toolchain env as above).
2. Stop the Bun relay. Note its working directory: that directory's
   `data/` is the live one.
3. Start relay-rs **from a directory whose `data/` is that same
   directory** (symlink it, or run relay-rs from the Bun checkout —
   its `public/` is identical). It opens and migrates the existing
   DB at boot, runs the same boot repair sweeps, and starts the
   mail/notes/Matrix poll loops at the same cadences:
   `./target/release/relay-rs` → `relay listening on http://localhost:3006`.
4. Sanity-check: `curl localhost:3006/api/status` (channel readiness
   + contact count), open the UI, send yourself a message on each
   configured channel, and watch one mail poll land (`lastPoll` in
   the status response). Settings show presence-only, as before.
5. Optionally start `ninep-server` alongside (loopback 9006).

**Rollback** is the reverse swap: stop relay-rs, start the Bun relay
against the same `data/`. Anything relay-rs wrote (messages,
attachments, settings, poll watermarks in `kv`) is in the shared
format and reads back in Bun; the only files relay-rs adds are
SQLite's own `-wal`/`-shm`, which both use. One caution either way:
never run both servers against the same `data/` at once — both poll
IMAP/Matrix and would double-import (dedupe keys would catch most of
it, but don't).

Real-account validation is still the operator's first-run check, as
it was for the Bun app: the port was verified end-to-end against
stubbed SMTP/IMAP/Matrix/Google backends and differential runs
against the Bun original (see [PARITY.md](PARITY.md)), never against
live accounts.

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
- [x] 4. `commitments.rs` + `nudges.rs` — commitment/decision CRUD,
  deterministic suggestion heuristics, adaptive phrasing loop (3 confirms
  teach / 3 dismissals retire / 6 revive, global promotion, 90-day decay),
  JSON/CSV export; unanswered/stale/staged-followup nudges with
  snooze/dismiss. The TS heuristics are regexes, so `commitments.rs`
  carries a small hand-rolled backtracking engine for exactly the
  constructs they use
- [x] 5. `smtp.rs` — plain / STARTTLS / implicit-TLS send + validate,
  AUTH LOGIN, MIME build (dot-stuffing, multipart attachments, base64
  chunking), Google Voice gateway addressing. STARTTLS upgrades the live
  socket (the Bun original reconnects with implicit TLS, which cannot
  work against a real 587 server); AUTH errors never echo credentials
- [x] 6. `imap.rs` core — implicit-TLS connect/LOGIN/SELECT, UID
  SEARCH, envelope/snippet/return-path fetch with literal merging,
  starred + unseen (marks \Seen), RFC 2047 headers, MIME text decode
  (base64/quoted-printable), Google Voice number/footer handling,
  email quote stripping
- [x] 7. `imap.rs` rest — attachment extraction (RFC 2231 filenames,
  nested multipart, size gates), Sent-folder discovery + UID-watermark
  sent-mail scan, sent-contact and GV SMS harvesting, GV thread-head
  lookup, latest-email-with, Message-ID envelope lookup, missed-call
  parsing. Charset decoding covers UTF-8/16 and the common
  single-byte encodings; an unsupported label (shift_jis, gbk) takes
  the TS unknown-label fallback
- [x] 8. `matrix.rs` + `google.rs` — Matrix send / /sync long-poll
  (own-echo skip, abort-returns-empty) / validate / joined rooms;
  Google OAuth URL + code exchange/refresh, People API account email
  and paginated contacts (primary-field picks, localeCompare sort).
  Both sit on a shared hand-rolled `fetch.rs` client (redirects per
  the fetch spec, Authorization stripped cross-origin) extracted from
  calfeed, which keeps its stricter same-scheme policy
- [x] 9. Server routes I — contacts (incl. agent contacts with
  presence-only credentials, Gravatar/photo avatars), Greenroom staged
  contacts (draft/extend/release/promote-with-swap), conversations and
  groups (archive, hidden archived DMs), messages: email/SMS/Matrix/
  agent send, multipart attachments, inline calendar invitations,
  failed-message recording + retry, read/seed-email. Sending helpers
  (`sendConversationMessage`, agent chat) ported with them; JSON key
  order differs from Bun's (serde_json sorts), field sets do not
- [x] 10. Server routes II — appointments/diary (personal entries,
  invite accept/decline/cancel, remove-pending, RSVP with a real
  METHOD:REPLY .ics emailed to the organizer), calendar-feed
  sync (preview only, `lastSyncAt` persisted) + import (uid::start
  dedupe, per-item imported/skipped results), shared-files list +
  filename search, attachment download (inline disposition, private
  cache). The 24h stale-invite sweep lives in `db.rs`; its poll-loop
  caller lands with unit 11
- [x] 11. Server routes III — relay email/notes feeds (Switchboard /
  Abba), settings (presence-only secrets, `__KEEP__` merge, service
  tests), Matrix rooms, Google OAuth/contacts/import/disconnect,
  recent-SMS + sent-contact harvests (5-minute caches), commitments /
  decisions / suggestions / nudges APIs with JSON+CSV export, manual
  poll, participant migration; the poll loops themselves (IMAP unseen
  import incl. GV SMS/missed-call/Greenroom, inbound attachments +
  .ics ingest, sent-mail UID-watermark sync, notes folder, Matrix
  /sync) on detached threads at the TS cadences, plus the boot repair
  sweeps (GV footer scrub, truncated-body/Message-ID repair,
  quote-strip)
- [x] 12. `ninep.rs` + `ninep_server.rs` — the vendored 9P2000 library
  (server + sequential client) and Relay's read-only tree
  (`/contacts/<id>/…`, `/threads/<conv>/…/messages/<msg>/…`) as a
  separate `ninep-server` binary, loopback port 9006
  (`NINEP_PORT`, `RELAY_DATA_DIR`), database opened read-only and
  never migrated there. Quirks kept: failed walks answer Rerror
  (no partial qids), no parent walk, writes must start at offset 0,
  reads cap at `msize - 11`
- [x] 13. Parity pass — every Bun `tests/*-check.ts` scenario mapped
  to its Rust tests and the frontend checks run against this repo's
  `public/` (14/15 files, 584 assertions; the one failure is a
  date bug in the Bun check itself), plus black-box binary tests
  (`tests/parity.rs`: fresh-directory boot, email/Matrix/agent
  sends and inbound Matrix poll against stubbed backends, restart
  persistence on the same DB, `ninep-server` read-only). Full
  mapping + consolidated deviations in [PARITY.md](PARITY.md)
- [x] 14. Hardening + cutover doc — a panicking handler answers 500
  and the connection/process carries on; poisoned locks recover
  (the DB lock rolls back any transaction a panic left open); poll
  iterations and the boot sweeps are panic-guarded so a bad tick
  can't silently stop a channel; connections are capped (256 HTTP /
  64 9P) instead of spawning unbounded threads; leading-blank-line
  and chunked-trailer floods are rejected; CR/LF is stripped from
  response header values; `config.json` saves atomically at mode
  0600. Cutover/rollback steps above

**The port is complete.** relay-rs is a drop-in replacement for the
Bun app: full REST API, frontend, poll loops, and the read-only 9P
tree, verified against the Bun original (PARITY.md). Cut over with
the steps above when ready; rollback is the reverse swap.

## Tests

```sh
cargo test
```

118 tests: per-module unit tests porting the Bun check scenarios,
`tests/http_server.rs` driving the HTTP layer over a real socket
(status, static, traversal, HEAD, chunked bodies, keep-alive), and
`tests/parity.rs` driving the shipped binaries black-box against
stubbed SMTP/Matrix/agent backends (see PARITY.md). Tests use
fixtures only — never a live `data/` directory or real mail/Matrix
accounts.

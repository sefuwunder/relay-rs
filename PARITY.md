# Parity pass (unit 13)

How the Bun app's test checks map onto this port, what was run
against what, and the deliberate deviations. The Bun tree
(`../relay/`) is the behavioral spec; nothing here modifies it.

## TS checks → Rust tests

Every `tests/*-check.ts` scenario in the Bun tree is ported as Rust
unit tests in the module it exercises (run: `cargo test`). Mapping
by check file:

| Bun check | Rust coverage |
|---|---|
| `agent-contacts-check.ts` | `server::agent_conversation_flow`, `contacts_crud_validation_and_agent_secrets`, `db::old_schema_migrates_with_backfill` |
| `archive-conversation-check.ts` | `server::conversations_groups_list_patch_archive`, `db::groups_dm_and_conversation_list` |
| `attachments-check.ts` | `server::messages_email_send_multipart_invite_and_retry`, `conversation_files_search_and_download`, `multipart_limits_and_parse_errors`, `smtp::build_message_multipart_and_cleaning` |
| `calendar-check.ts` | `ical::*` round-trip/TZID/folding, `server::appointments_diary_status_and_remove`, `appointment_rsvp_emails_organizer`, inbound `.ics` in `poll_loops_over_stub_imap_and_matrix` |
| `commitments-check.ts` | `commitments::*` CRUD/heuristics/learning loop/export, `server::commitments_decisions_suggestions_nudges_routes` |
| `dates-check.ts` | `dates::*` pinned to America/New_York, `tz::*` offsets/POSIX rules |
| `groups-check.ts` | group threading in `server::poll_loops_over_stub_imap_and_matrix`, `db::groups_dm_and_conversation_list` |
| `ical-import-check.ts` | `calfeed::*` matching/preview/feed-fetch modes, `server::calendar_sync_and_import` |
| `imap-attachments-check.ts` | `imap::attachment_parser_cases`, `sent_harvest_lookup_and_attachments_over_stub`, poll-loop attachment ingest |
| `invite-remove-check.js` / `invite-sweep-check.ts` | `server::appointments_diary_status_and_remove`, `db::sweep_stale_appointments` (via `attachments_appointments_and_deletion`), sweep call in `poll_mail` |
| `migrate-check.ts` | `server::migrate_participants_and_boot_sweeps` |
| `missed-call-check.ts` | `imap::gv_quotes_mime_and_missed_calls`, missed-call import in the poll-loop test |
| `ninep-relay.test.ts` | `ninep_server::relay_tree_reads`, `relay_tree_is_read_only`, `missing_database_plain_message`; `ninep::*` protocol/client |
| `nudges-check.ts` | `nudges::*` scenarios A–D, routes in `commitments_decisions_suggestions_nudges_routes` |
| `relay-emails-check.ts` / `relay-notes-emails-check.ts` | `server::settings_feeds_google_and_import`, `db::messages_feeds_and_notes` |
| `sent-mail-check.ts` | `imap::sent_harvest_lookup_and_attachments_over_stub`, sent sync + watermark in the poll-loop test |
| `staged-check.ts` | `db::staged_validation_lifecycle_and_pseudo`, `server::staged_lifecycle_and_promote`, `staged_promote_full_circle_swap`, staged inbound in the poll-loop test |

On top of the in-process ports, `tests/parity.rs` drives the real
binaries black-box: fresh-directory boot (creates `./data/relay.db`,
bad `PORT` is a startup error), frontend served byte-for-byte,
email + multipart-attachment + Matrix + agent sends against stubbed
backends over real sockets, inbound Matrix through the binary's own
poll loop (imported exactly once), settings presence-only over the
wire, restart against the same data directory with no duplicates
(the cutover contract), and `ninep-server` reading that same DB
read-only. `tests/http_server.rs` covers the HTTP layer over a
socket (keep-alive, chunked bodies, HEAD, traversal, SPA fallback).

Per-unit differential runs against the Bun originals (temp harnesses,
deleted after) are logged in the port progress record: dates/ical
(945 + 135 + 60 cases), commitments heuristics (254 texts × 2),
SMTP MIME build, IMAP pure parsers (97 cases), Matrix/Google
request/response shapes, routes I–III request sequences
(41 + 25 + 53 requests), and 153 raw 9P frames — all identical
modulo ids/timestamps and the deviations below.

## Frontend checks

`public/` is copied unchanged (`diff -r` against the Bun tree is
clean), so the Bun frontend checks were run against this repo's
`public/` by copying `tests/*.js` to a temp tree whose `public/`
symlinks here: 14 of 15 files pass (584 assertions). The one
failure is pre-existing in the Bun check itself, not the port:
`commitments-ui-check.js` captures `today` from the real clock
(line 120) but freezes `Date` to 2026-09-20 for the nudge section,
so "nudge marks seen for the day" only passes when run on
2026-09-20. The frontend code under test is byte-identical either
way; fixing the check belongs to the Bun tree.

## Deliberate deviations (consolidated)

Each is also documented at its module header / README unit entry.

- **SMTP STARTTLS** upgrades the live socket (rustls). The Bun
  original closes and reconnects with implicit TLS expecting a
  greeting, which cannot work against a real 587 server.
- **SMTP AUTH errors** never echo the server line (the Bun original
  embeds its first word — the base64 password — in the error).
- **Socket timeouts**: SMTP/IMAP/Matrix/Google calls cap at 30s
  (Bun waits forever after connect; Matrix `/sync` keeps its
  timeout+10s abort-returns-empty semantics verbatim). Generic
  fetch bodies cap at 64 MB.
- **Charset decoding** covers UTF-8/16 and the common single-byte
  encodings; a valid-but-unsupported label (shift_jis, gbk) takes
  the TS unknown-label fallback.
- **Calendar feed fetch** advertises identity only (no gzip); a
  force-gzip server would need an inflate the port doesn't carry.
- **JSON key order** is sorted (serde_json) vs Bun insertion order;
  field sets and values are identical. Non-object JSON request
  bodies read as `{}` where Bun throws engine TypeErrors; the
  multipart parse-failure message is fixed text (Bun's is runtime
  text); slice caps count chars; invite/diary dates parse the ISO
  subset JS `Date` accepts.
- **Google**: transport failures are status 0 (Bun propagates raw
  fetch errors); redirect URI is built from the Host header over
  plain HTTP; `localeCompare` is exact for Latin script,
  approximate otherwise.
- **Matrix**: a non-JSON 200 `/sync` body is status 0 (Bun throws
  dereferencing `next_batch`).
- **Poll loops**: an overrunning poll delays the next instead of
  overlapping (`setInterval` would overlap).
- **Hardening (unit 14)**: failure modes differ from Bun where Bun's
  are runtime accidents — a panicking handler answers
  `500 {"error":"internal error"}` and the process carries on (Bun
  surfaces an engine error), poisoned locks recover instead of
  cascading panics (DB lock rolls back a dangling transaction),
  poll ticks/boot sweeps are panic-guarded, connections are capped
  (256 HTTP / 64 9P), blank-line/trailer floods are rejected,
  response-header CR/LF is stripped, and `config.json` is saved
  atomically at mode 0600 (Bun writes it directly, default mode).
  Happy-path behavior is unchanged.
- **9P**: node errors carry sqlite's message text where Bun's
  differs; the protocol quirks (Rerror on failed walk, no parent
  walk, offset-0 writes, `msize - 11` read cap) are kept verbatim.

Real-account validation (live IMAP/SMTP/Matrix/Google) remains
user-side, exactly as it was for the Bun app: every check above ran
against stubbed backends or fixtures, never a live account or the
live data directory.

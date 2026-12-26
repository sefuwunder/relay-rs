//! Relay — small-group unified messaging: email, SMS (Google Voice
//! gateways), Matrix. Rust port of the Bun app; the TS code is the
//! behavioral spec (same port, REST API, SQLite file, and frontend).
//!
//! Private data (contacts, messages, credentials) lives in gitignored
//! `./data` and is never pushed.

pub mod app;
pub mod calfeed;
pub mod commitments;
pub mod config;
pub mod dates;
pub mod db;
pub mod fetch;
pub mod google;
pub mod http;
pub mod ical;
pub mod imap;
pub mod matrix;
pub mod ninep;
pub mod ninep_server;
pub mod nudges;
pub mod server;
pub mod smtp;
pub mod tz;

//! Relay — small-group unified messaging: email, SMS (Google Voice
//! gateways), Matrix. Rust port of the Bun app; the TS code is the
//! behavioral spec (same port, REST API, SQLite file, and frontend).
//!
//! Private data (contacts, messages, credentials) lives in gitignored
//! `./data` and is never pushed.

use std::sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};

/// Lock, recovering from poisoning instead of panicking. A handler or
/// poll iteration that panics while holding a lock must not wedge the
/// whole process (every later `.expect("… lock")` would panic too);
/// the guarded state here (settings, caches, poll status) is plain
/// data a partial update leaves usable, and `Db` rolls back any open
/// transaction when it recovers its connection lock.
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `lock` for the read side of an `RwLock`.
pub fn read_lock<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(|e| e.into_inner())
}

/// `lock` for the write side of an `RwLock`.
pub fn write_lock<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(|e| e.into_inner())
}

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

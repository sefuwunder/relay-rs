//! ninep_server.rs — Relay as a read-only 9P2000 tree.
//! Port of `src/ninep-server.ts`; run via the `ninep-server` binary:
//!   RELAY_DATA_DIR (default: <repo>/data) — relay.db lives here.
//!   NINEP_PORT (default 9006), loopback only.
//!
//! Tree (read-only; writes answer "permission denied"):
//!   /contacts/<id>/{name, email, gv_number, matrix_id, notes}
//!   /threads/<conv>/{name, is_group, members, member_names,
//!                    messages/<msg>/{channel, direction, subject, body, created, participants}}
//!
//! members lists contact ids, one per line; member_names lists names.
//! Message files are the raw bodies; subject is empty for chat messages.
//!
//! As in the TS, the database is opened read-only and never migrated
//! here (run the relay app once to create/migrate it), listings and
//! member/message lookups query fresh on every walk/read, while the
//! field files of a contact/thread/message serve the row snapshot
//! taken when that node was resolved. Column values stringify the way
//! `TextEncoder().encode(value)` coerces them in the TS (NULL ->
//! "null", a missing column -> "undefined", numbers via JS printing),
//! and `participants` keeps its `|| ""` fallback.

use crate::db::now_millis;
use crate::ninep::{serve_ninep, DirEntry, DirNode, FileNode, NinePServer, Node};
use rusqlite::types::Value;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

type Row = HashMap<String, Value>;
type SharedDb = Arc<Mutex<Connection>>;

fn text_file(
    name: &str,
    path: String,
    get: impl Fn() -> Result<String, String> + Send + Sync + 'static,
) -> Node {
    let get = Arc::new(get);
    let get_len = Arc::clone(&get);
    let get_read = Arc::clone(&get);
    Node::File(FileNode {
        name: name.to_string(),
        path,
        len: Arc::new(move || Ok(get_len()?.len() as u64)),
        read: Arc::new(move |off, count| {
            let bytes = get_read()?.into_bytes();
            let start = (off as usize).min(bytes.len());
            let end = off.saturating_add(count).min(bytes.len() as u64) as usize;
            Ok(if end <= start {
                Vec::new()
            } else {
                bytes[start..end].to_vec()
            })
        }),
        write: None,
        truncate: None,
        remove: None,
        mtime: Arc::new(now_millis),
    })
}

fn dir(
    name: &str,
    path: &str,
    list: impl Fn() -> Result<Vec<DirEntry>, String> + Send + Sync + 'static,
    get: impl Fn(&str) -> Result<Option<Node>, String> + Send + Sync + 'static,
) -> DirNode {
    DirNode {
        name: name.to_string(),
        path: path.to_string(),
        list: Arc::new(list),
        get: Arc::new(get),
        create: None,
        remove: None,
        mtime: Arc::new(now_millis),
    }
}

/// `TextEncoder().encode(value)`: the value coerces via JS String().
/// A column the row doesn't have is `undefined` in the TS.
fn js_string(value: Option<&Value>) -> String {
    match value {
        None => "undefined".to_string(),
        Some(Value::Null) => "null".to_string(),
        Some(Value::Integer(i)) => crate::fetch::js_number_to_string(*i as f64),
        Some(Value::Real(f)) => crate::fetch::js_number_to_string(*f),
        Some(Value::Text(s)) => s.clone(),
        // String(Uint8Array) joins the bytes with commas.
        Some(Value::Blob(b)) => b
            .iter()
            .map(|x| x.to_string())
            .collect::<Vec<_>>()
            .join(","),
    }
}

fn js_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Integer(i)) => *i != 0,
        Some(Value::Real(f)) => *f != 0.0 && !f.is_nan(),
        Some(Value::Text(s)) => !s.is_empty(),
        Some(Value::Blob(_)) => true,
    }
}

fn all(db: &SharedDb, sql: &str, args: &[&str]) -> Result<Vec<Row>, String> {
    let conn = db
        .lock()
        .map_err(|_| "database lock poisoned".to_string())?;
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
    let cols: Vec<String> = stmt.column_names().iter().map(|s| s.to_string()).collect();
    let params: Vec<&dyn rusqlite::ToSql> =
        args.iter().map(|a| a as &dyn rusqlite::ToSql).collect();
    let rows = stmt
        .query_map(params.as_slice(), |row| {
            let mut map = Row::new();
            for (i, col) in cols.iter().enumerate() {
                map.insert(col.clone(), row.get::<_, Value>(i)?);
            }
            Ok(map)
        })
        .map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| e.to_string())?);
    }
    Ok(out)
}

fn one(db: &SharedDb, sql: &str, args: &[&str]) -> Result<Option<Row>, String> {
    Ok(all(db, sql, args)?.into_iter().next())
}

fn field_file(row: &Arc<Row>, name: &str, path: String, column: &str) -> Node {
    let row = Arc::clone(row);
    let column = column.to_string();
    text_file(name, path, move || Ok(js_string(row.get(&column))))
}

fn msg_node(conv_id: &str, m: Row) -> DirNode {
    let m = Arc::new(m);
    let msg_id = js_string(m.get("id"));
    let conv_id = conv_id.to_string();
    dir(
        &msg_id.clone(),
        &format!("/threads/{conv_id}/messages/{msg_id}"),
        || {
            Ok([
                "channel",
                "direction",
                "subject",
                "body",
                "created",
                "participants",
            ]
            .iter()
            .map(|name| DirEntry {
                name: name.to_string(),
                is_dir: false,
            })
            .collect())
        },
        move |n| {
            let p = format!("/threads/{conv_id}/messages/{msg_id}/{n}");
            let node = match n {
                "channel" => field_file(&m, n, p, "channel"),
                "direction" => field_file(&m, n, p, "direction"),
                "subject" => field_file(&m, n, p, "subject"),
                "body" => field_file(&m, n, p, "body"),
                "created" => field_file(&m, n, p, "created_at"),
                "participants" => {
                    let m = Arc::clone(&m);
                    text_file(n, p, move || {
                        let v = m.get("participants");
                        Ok(if js_truthy(v) {
                            js_string(v)
                        } else {
                            String::new()
                        })
                    })
                }
                _ => return Ok(None),
            };
            Ok(Some(node))
        },
    )
}

fn thread_node(db: &SharedDb, c: Row) -> DirNode {
    let c = Arc::new(c);
    let conv_id = js_string(c.get("id"));
    let db = Arc::clone(db);
    dir(
        &conv_id.clone(),
        &format!("/threads/{conv_id}"),
        || {
            Ok(vec![
                DirEntry {
                    name: "name".into(),
                    is_dir: false,
                },
                DirEntry {
                    name: "is_group".into(),
                    is_dir: false,
                },
                DirEntry {
                    name: "members".into(),
                    is_dir: false,
                },
                DirEntry {
                    name: "member_names".into(),
                    is_dir: false,
                },
                DirEntry {
                    name: "messages".into(),
                    is_dir: true,
                },
            ])
        },
        move |n| {
            let p = format!("/threads/{conv_id}/{n}");
            let node = match n {
                "name" => field_file(&c, n, p, "name"),
                "is_group" => {
                    let c = Arc::clone(&c);
                    text_file(n, p, move || {
                        Ok(if js_truthy(c.get("is_group")) {
                            "1".to_string()
                        } else {
                            "0".to_string()
                        })
                    })
                }
                "members" => {
                    let (db, conv_id) = (Arc::clone(&db), conv_id.clone());
                    text_file(n, p, move || {
                        let rows = all(
                            &db,
                            "SELECT contact_id FROM members WHERE conversation_id = ?",
                            &[&conv_id],
                        )?;
                        let ids: Vec<String> = rows
                            .iter()
                            .map(|m| js_string(m.get("contact_id")))
                            .collect();
                        Ok(ids.join("\n") + "\n")
                    })
                }
                "member_names" => {
                    let (db, conv_id) = (Arc::clone(&db), conv_id.clone());
                    text_file(n, p, move || {
                        let rows = all(
                            &db,
                            "SELECT c.name FROM members m JOIN contacts c ON c.id = m.contact_id \
                             WHERE m.conversation_id = ? ORDER BY c.name",
                            &[&conv_id],
                        )?;
                        let names: Vec<String> =
                            rows.iter().map(|m| js_string(m.get("name"))).collect();
                        Ok(names.join("\n") + "\n")
                    })
                }
                "messages" => {
                    let (db_list, db_get) = (Arc::clone(&db), Arc::clone(&db));
                    let (conv_list, conv_get) = (conv_id.clone(), conv_id.clone());
                    Node::Dir(dir(
                        "messages",
                        &format!("/threads/{conv_id}/messages"),
                        move || {
                            let rows = all(
                                &db_list,
                                "SELECT id FROM messages WHERE conversation_id = ? ORDER BY created_at",
                                &[&conv_list],
                            )?;
                            Ok(rows
                                .iter()
                                .map(|m| DirEntry {
                                    name: js_string(m.get("id")),
                                    is_dir: true,
                                })
                                .collect())
                        },
                        move |mid| {
                            let m = one(
                                &db_get,
                                "SELECT * FROM messages WHERE id = ? AND conversation_id = ?",
                                &[mid, &conv_get],
                            )?;
                            Ok(m.map(|m| Node::Dir(msg_node(&conv_get, m))))
                        },
                    ))
                }
                _ => return Ok(None),
            };
            Ok(Some(node))
        },
    )
}

pub fn build_relay_tree(db: SharedDb) -> DirNode {
    let threads = {
        let (db_list, db_get) = (Arc::clone(&db), Arc::clone(&db));
        dir(
            "threads",
            "/threads",
            move || {
                let rows = all(
                    &db_list,
                    "SELECT id FROM conversations ORDER BY created_at",
                    &[],
                )?;
                Ok(rows
                    .iter()
                    .map(|c| DirEntry {
                        name: js_string(c.get("id")),
                        is_dir: true,
                    })
                    .collect())
            },
            move |id| {
                let c = one(&db_get, "SELECT * FROM conversations WHERE id = ?", &[id])?;
                Ok(c.map(|c| Node::Dir(thread_node(&db_get, c))))
            },
        )
    };

    let contacts = {
        let (db_list, db_get) = (Arc::clone(&db), Arc::clone(&db));
        dir(
            "contacts",
            "/contacts",
            move || {
                let rows = all(&db_list, "SELECT id FROM contacts ORDER BY name", &[])?;
                Ok(rows
                    .iter()
                    .map(|c| DirEntry {
                        name: js_string(c.get("id")),
                        is_dir: true,
                    })
                    .collect())
            },
            move |id| {
                let Some(c) = one(&db_get, "SELECT * FROM contacts WHERE id = ?", &[id])? else {
                    return Ok(None);
                };
                let c = Arc::new(c);
                let id = id.to_string();
                Ok(Some(Node::Dir(dir(
                    &id.clone(),
                    &format!("/contacts/{id}"),
                    || {
                        Ok(["name", "email", "gv_number", "matrix_id", "notes"]
                            .iter()
                            .map(|name| DirEntry {
                                name: name.to_string(),
                                is_dir: false,
                            })
                            .collect())
                    },
                    move |n| {
                        let p = format!("/contacts/{id}/{n}");
                        let node = match n {
                            "name" | "email" | "gv_number" | "matrix_id" | "notes" => {
                                field_file(&c, n, p, n)
                            }
                            _ => return Ok(None),
                        };
                        Ok(Some(node))
                    },
                ))))
            },
        )
    };

    let contacts = Arc::new(contacts);
    let threads = Arc::new(threads);
    dir(
        "",
        "/",
        || {
            Ok(vec![
                DirEntry {
                    name: "contacts".into(),
                    is_dir: true,
                },
                DirEntry {
                    name: "threads".into(),
                    is_dir: true,
                },
            ])
        },
        move |n| {
            Ok(match n {
                "contacts" => Some(Node::Dir((*contacts).clone())),
                "threads" => Some(Node::Dir((*threads).clone())),
                _ => None,
            })
        },
    )
}

pub fn start_relay_ninep(
    db_path: &Path,
    port: u16,
    hostname: Option<&str>,
) -> Result<NinePServer, String> {
    if !db_path.exists() {
        return Err(format!(
            "relay database not found: {}\n\
             Run the relay app once to create it, or set RELAY_DATA_DIR to the directory holding relay.db.",
            db_path.display()
        ));
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    serve_ninep(
        build_relay_tree(Arc::new(Mutex::new(conn))),
        hostname.unwrap_or("127.0.0.1"),
        port,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ninep::NinePClient;
    use std::path::PathBuf;

    /// The ninep-relay.test.ts fixture, verbatim.
    fn fixture_db() -> (PathBuf, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let tmp = std::env::temp_dir().join(format!(
            "relay-9p-{}-{}-{}",
            std::process::id(),
            now_millis(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let db_path = tmp.join("relay.db");
        let db = Connection::open(&db_path).unwrap();
        db.execute_batch(
            "CREATE TABLE conversations (id TEXT PRIMARY KEY, name TEXT NOT NULL DEFAULT '',
               is_group INTEGER NOT NULL DEFAULT 0, matrix_room_id TEXT NOT NULL DEFAULT '',
               last_read_at TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
             CREATE TABLE members (conversation_id TEXT NOT NULL, contact_id TEXT NOT NULL);
             CREATE TABLE messages (id TEXT PRIMARY KEY, conversation_id TEXT NOT NULL,
               channel TEXT NOT NULL, direction TEXT NOT NULL, body TEXT NOT NULL DEFAULT '',
               subject TEXT NOT NULL DEFAULT '', external_id TEXT NOT NULL DEFAULT '',
               message_id TEXT NOT NULL DEFAULT '', participants TEXT NOT NULL DEFAULT '',
               status TEXT NOT NULL DEFAULT '', created_at TEXT NOT NULL);
             CREATE TABLE contacts (id TEXT PRIMARY KEY, name TEXT NOT NULL,
               email TEXT NOT NULL DEFAULT '', gv_number TEXT NOT NULL DEFAULT '',
               matrix_id TEXT NOT NULL DEFAULT '', matrix_room_id TEXT NOT NULL DEFAULT '',
               color TEXT NOT NULL DEFAULT '', notes TEXT NOT NULL DEFAULT '');
             INSERT INTO contacts (id, name, email) VALUES ('c1', 'Jane Acme', 'jane@acme.example');
             INSERT INTO conversations (id, name, is_group, created_at) VALUES ('conv-1', 'Jane Acme', 0, '2026-10-28');
             INSERT INTO conversations (id, name, is_group, created_at) VALUES ('conv-2', 'Team', 1, '2026-10-28');
             INSERT INTO members (conversation_id, contact_id) VALUES ('conv-1', 'c1');
             INSERT INTO messages (id, conversation_id, channel, direction, body, subject, participants, created_at)
               VALUES ('m1', 'conv-1', 'email', 'in', 'Hi there', 'Hello', '[\"c1\"]', '2026-10-28T10:00:00Z');",
        )
        .unwrap();
        drop(db);
        (tmp, db_path)
    }

    #[test]
    fn relay_tree_reads() {
        let (tmp, db_path) = fixture_db();
        let server = start_relay_ninep(&db_path, 0, None).unwrap();
        let mut c = NinePClient::new();
        c.connect("127.0.0.1", server.port).unwrap();
        let mut root: Vec<String> = c
            .list_dir("/")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        root.sort();
        assert_eq!(root, ["contacts", "threads"]);
        assert_eq!(c.read_file("/threads/conv-1/name").unwrap(), "Jane Acme");
        assert_eq!(c.read_file("/threads/conv-1/is_group").unwrap(), "0");
        assert_eq!(c.read_file("/threads/conv-2/is_group").unwrap(), "1");
        assert!(c
            .read_file("/threads/conv-1/member_names")
            .unwrap()
            .contains("Jane Acme"));
        assert_eq!(c.read_file("/threads/conv-1/members").unwrap(), "c1\n");
        assert_eq!(c.read_file("/threads/conv-2/members").unwrap(), "\n");
        assert_eq!(
            c.read_file("/threads/conv-1/messages/m1/body").unwrap(),
            "Hi there"
        );
        assert_eq!(
            c.read_file("/threads/conv-1/messages/m1/channel").unwrap(),
            "email"
        );
        assert_eq!(
            c.read_file("/threads/conv-1/messages/m1/subject").unwrap(),
            "Hello"
        );
        assert_eq!(
            c.read_file("/threads/conv-1/messages/m1/participants")
                .unwrap(),
            "[\"c1\"]"
        );
        assert_eq!(
            c.read_file("/threads/conv-1/messages/m1/created").unwrap(),
            "2026-10-28T10:00:00Z"
        );
        assert_eq!(
            c.read_file("/contacts/c1/email").unwrap(),
            "jane@acme.example"
        );
        assert_eq!(c.read_file("/contacts/c1/notes").unwrap(), "");
        let threads: Vec<String> = c
            .list_dir("/threads")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(threads, ["conv-1", "conv-2"]);
        // Unknown ids/files do not exist.
        assert_eq!(
            c.read_file("/threads/nope/name").unwrap_err(),
            "file does not exist"
        );
        assert_eq!(
            c.read_file("/contacts/c1/nope").unwrap_err(),
            "file does not exist"
        );
        c.close();
        server.stop();
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn relay_tree_is_read_only() {
        let (tmp, db_path) = fixture_db();
        let server = start_relay_ninep(&db_path, 0, None).unwrap();
        let mut c = NinePClient::new();
        c.connect("127.0.0.1", server.port).unwrap();
        assert_eq!(
            c.write_file("/threads/conv-1/name", "Nope").unwrap_err(),
            "permission denied"
        );
        assert_eq!(c.mkdir("/threads/new").unwrap_err(), "permission denied");
        assert_eq!(
            c.create_file("/threads/new").unwrap_err(),
            "permission denied"
        );
        c.close();
        server.stop();
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn missing_database_plain_message() {
        let (tmp, _) = fixture_db();
        let err = start_relay_ninep(&tmp.join("nope.db"), 0, None).unwrap_err();
        assert!(err.starts_with("relay database not found: "), "{err}");
        assert!(err.contains("nope.db"), "{err}");
        std::fs::remove_dir_all(&tmp).unwrap();
    }
}

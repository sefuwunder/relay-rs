//! ninep.rs — minimal 9P2000 file server + client, hand-rolled, no deps
//! beyond std. Port of the vendored `src/ninep.ts` (the shared library
//! for the executive-desk 9P surfaces; do not fork it per app — this is
//! the same code in Rust).
//!
//! v1 scope, stated plainly (as in the TS):
//! - No authentication: Tauth answers "no authentication required".
//!   Run these servers on loopback only.
//! - No Twstat: answers "not supported". Nothing in the desk needs it.
//! - File writes replace the whole value and must start at offset 0.
//!   There is no append semantics in v1.
//! - Directories are served as stat streams, as 9P requires.
//!
//! Tree interface: an app supplies a root [`DirNode`]. Nodes are resolved
//! fresh on every walk, so the tree always reflects the live database.
//!
//! Behavioral notes carried over from the TS, quirks included:
//! - A failed walk answers Rerror immediately (no partial Rwalk qids),
//!   and the target fid is left unset (or unchanged, walking in place).
//! - ".." walks are refused ("no parent walk"); there is no parent.
//! - Topen records `opened` but Tread/Twrite never check it.
//! - Tread is capped at `msize - 11`; the client's `read_file` therefore
//!   loops until a zero-length read instead of trusting short reads,
//!   while `list_dir` does a single read and truncates huge directories
//!   exactly like the TS.
//! - Malformed frames: the TS Reader reads past the end as zeroes
//!   (undefined coerced) and string/raw slices truncate; the same here.
//!   A frame size under 7 or over 1 MiB closes the connection.
//! - Node callbacks that fail answer Rerror with the error message, and
//!   the connection stays up. (The TS throws; here callbacks return
//!   `Result<_, String>`.)
//! - Strings decode as UTF-8 with replacement, like TextDecoder.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

pub const TVERSION: u8 = 100;
pub const RVERSION: u8 = 101;
pub const TAUTH: u8 = 102;
pub const RAUTH: u8 = 103;
pub const TATTACH: u8 = 104;
pub const RATTACH: u8 = 105;
pub const RERROR: u8 = 107;
pub const TFLUSH: u8 = 108;
pub const RFLUSH: u8 = 109;
pub const TWALK: u8 = 110;
pub const RWALK: u8 = 111;
pub const TOPEN: u8 = 112;
pub const ROPEN: u8 = 113;
pub const TCREATE: u8 = 114;
pub const RCREATE: u8 = 115;
pub const TREAD: u8 = 116;
pub const RREAD: u8 = 117;
pub const TWRITE: u8 = 118;
pub const RWRITE: u8 = 119;
pub const TCLUNK: u8 = 120;
pub const RCLUNK: u8 = 121;
pub const TREMOVE: u8 = 122;
pub const RREMOVE: u8 = 123;
pub const TSTAT: u8 = 124;
pub const RSTAT: u8 = 125;
pub const TWSTAT: u8 = 126;

pub const NOTAG: u16 = 0xffff;
pub const NOFID: u32 = 0xffffffff;
pub const DMDIR: u32 = 0x80000000;
const QTDIR: u8 = 0x80;
const QTFILE: u8 = 0x00;
const OTRUNC: u8 = 0x10;

// ---------- tree interface ----------

pub type LenFn = Arc<dyn Fn() -> Result<u64, String> + Send + Sync>;
pub type ReadFn = Arc<dyn Fn(u64, u64) -> Result<Vec<u8>, String> + Send + Sync>;
pub type WriteFn = Arc<dyn Fn(u64, &[u8]) -> Result<u32, String> + Send + Sync>;
pub type VoidFn = Arc<dyn Fn() -> Result<(), String> + Send + Sync>;
pub type MtimeFn = Arc<dyn Fn() -> i64 + Send + Sync>;
pub type ListFn = Arc<dyn Fn() -> Result<Vec<DirEntry>, String> + Send + Sync>;
pub type GetFn = Arc<dyn Fn(&str) -> Result<Option<Node>, String> + Send + Sync>;
pub type CreateFn = Arc<dyn Fn(&str, bool) -> Result<Node, String> + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Clone)]
pub struct FileNode {
    pub name: String,
    pub path: String,
    pub len: LenFn,
    pub read: ReadFn,
    pub write: Option<WriteFn>,
    pub truncate: Option<VoidFn>,
    pub remove: Option<VoidFn>,
    pub mtime: MtimeFn,
}

#[derive(Clone)]
pub struct DirNode {
    pub name: String,
    pub path: String,
    pub list: ListFn,
    pub get: GetFn,
    pub create: Option<CreateFn>,
    pub remove: Option<VoidFn>,
    pub mtime: MtimeFn,
}

#[derive(Clone)]
pub enum Node {
    File(FileNode),
    Dir(DirNode),
}

impl Node {
    pub fn name(&self) -> &str {
        match self {
            Node::File(f) => &f.name,
            Node::Dir(d) => &d.name,
        }
    }
    pub fn path(&self) -> &str {
        match self {
            Node::File(f) => &f.path,
            Node::Dir(d) => &d.path,
        }
    }
    pub fn is_dir(&self) -> bool {
        matches!(self, Node::Dir(_))
    }
    fn mtime(&self) -> i64 {
        match self {
            Node::File(f) => (f.mtime)(),
            Node::Dir(d) => (d.mtime)(),
        }
    }
    fn remove_fn(&self) -> Option<&VoidFn> {
        match self {
            Node::File(f) => f.remove.as_ref(),
            Node::Dir(d) => d.remove.as_ref(),
        }
    }
}

// ---------- encoding helpers ----------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Qid {
    pub qtype: u8,
    pub vers: u32,
    pub path: u64,
}

#[derive(Default)]
struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.bytes.push(v);
        self
    }
    fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes.extend_from_slice(&v.to_le_bytes());
        self
    }
    fn str(&mut self, s: &str) -> &mut Self {
        // The TS writes the full byte length truncated to u16 by the
        // Writer, then all the bytes; keep that.
        self.u16(s.len() as u16);
        self.bytes.extend_from_slice(s.as_bytes());
        self
    }
    fn raw(&mut self, b: &[u8]) -> &mut Self {
        self.bytes.extend_from_slice(b);
        self
    }
    fn qid(&mut self, q: &Qid) -> &mut Self {
        self.u8(q.qtype).u32(q.vers).u64(q.path)
    }
    fn buf(self) -> Vec<u8> {
        self.bytes
    }
}

/// Reads past the end yield zeroes and slices truncate, matching the TS
/// Reader over a Uint8Array (undefined coerces to 0 in the shifts).
struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader { b, pos: 0 }
    }
    fn byte(&self, i: usize) -> u8 {
        self.b.get(i).copied().unwrap_or(0)
    }
    fn u8(&mut self) -> u8 {
        let v = self.byte(self.pos);
        self.pos += 1;
        v
    }
    fn u16(&mut self) -> u16 {
        let v = self.byte(self.pos) as u16 | ((self.byte(self.pos + 1) as u16) << 8);
        self.pos += 2;
        v
    }
    fn u32(&mut self) -> u32 {
        let v = self.byte(self.pos) as u32
            | ((self.byte(self.pos + 1) as u32) << 8)
            | ((self.byte(self.pos + 2) as u32) << 16)
            | ((self.byte(self.pos + 3) as u32) << 24);
        self.pos += 4;
        v
    }
    fn u64(&mut self) -> u64 {
        let mut v = 0u64;
        for i in 0..8 {
            v |= (self.byte(self.pos + i) as u64) << (i * 8);
        }
        self.pos += 8;
        v
    }
    fn str(&mut self) -> String {
        let n = self.u16() as usize;
        let end = (self.pos + n).min(self.b.len());
        let s = if self.pos < self.b.len() {
            String::from_utf8_lossy(&self.b[self.pos..end]).into_owned()
        } else {
            String::new()
        };
        self.pos += n;
        s
    }
    fn raw(&mut self, n: usize) -> Vec<u8> {
        let end = (self.pos + n).min(self.b.len());
        let s = if self.pos < self.b.len() {
            self.b[self.pos..end].to_vec()
        } else {
            Vec::new()
        };
        self.pos += n;
        s
    }
    fn qid(&mut self) -> Qid {
        Qid {
            qtype: self.u8(),
            vers: self.u32(),
            path: self.u64(),
        }
    }
}

fn fnv(path: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for c in path.bytes() {
        h ^= c as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn qid_for(node: &Node) -> Qid {
    Qid {
        qtype: if node.is_dir() { QTDIR } else { QTFILE },
        vers: 0,
        path: fnv(node.path()),
    }
}

fn stat_of(node: &Node) -> Result<Vec<u8>, String> {
    let mut w = Writer::default();
    let name = node.name();
    let uid = "user";
    // size of everything after the size field itself
    let size =
        2 + 4 + 13 + 4 + 4 + 4 + 8 + (2 + name.len()) + (2 + uid.len()) + (2 + uid.len()) + 2;
    w.u16(size as u16);
    w.u16(0); // type
    w.u32(0); // dev
    w.qid(&qid_for(node));
    let mode = if node.is_dir() { 0o755 | DMDIR } else { 0o644 };
    w.u32(mode);
    // Math.floor(mtime() / 1000), truncated to u32 by the Writer.
    let mt = node.mtime().div_euclid(1000) as u32;
    w.u32(mt); // atime
    w.u32(mt); // mtime
    let len = match node {
        Node::Dir(_) => 0,
        Node::File(f) => (f.len)()?,
    };
    w.u64(len);
    w.str(name);
    w.str("user"); // uid
    w.str("user"); // gid
    w.str(""); // muid
    Ok(w.buf())
}

fn msg(mtype: u8, tag: u16, body: &[u8]) -> Vec<u8> {
    let total = 7 + body.len();
    let mut w = Writer::default();
    w.u32(total as u32).u8(mtype).u16(tag).raw(body);
    w.buf()
}

fn rerror(tag: u16, ename: &str) -> Vec<u8> {
    let mut w = Writer::default();
    w.str(ename);
    msg(RERROR, tag, &w.buf())
}

// ---------- server ----------

struct Fid {
    node: Node,
    #[allow(dead_code)] // recorded on Topen, never checked (as in the TS)
    opened: bool,
}

struct ConnState {
    fids: HashMap<u32, Fid>,
    msize: u32,
}

/// A running 9P server. The TS `serveNineP` returns the Bun listener
/// (`.port`, `.stop()`); this is the same shape.
pub struct NinePServer {
    pub port: u16,
    addr: std::net::SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for NinePServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NinePServer")
            .field("port", &self.port)
            .finish()
    }
}

impl NinePServer {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept; the loop sees the flag and exits.
        let _ = TcpStream::connect(self.addr);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Serve `root` on `hostname:port` (loopback by default at call sites;
/// no authentication — see the module header). Thread per connection,
/// like the rest of the port.
pub fn serve_ninep(root: DirNode, hostname: &str, port: u16) -> io::Result<NinePServer> {
    let listener = TcpListener::bind((hostname, port))?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let root = Arc::new(Node::Dir(root));
    let handle = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            // Loopback-only, but still bound the thread-per-connection
            // fan-out (see http::ConnectionLimiter).
            let limiter = Arc::new(crate::http::ConnectionLimiter::new(64));
            for stream in listener.incoming() {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                match stream {
                    Ok(stream) => {
                        let Some(permit) = limiter.try_acquire() else {
                            continue; // at cap: drop the stream
                        };
                        let root = Arc::clone(&root);
                        std::thread::spawn(move || {
                            let _permit = permit;
                            handle_conn(stream, &root);
                        });
                    }
                    Err(_) => break,
                }
            }
        })
    };
    Ok(NinePServer {
        port: addr.port(),
        addr,
        stop,
        handle: Some(handle),
    })
}

fn handle_conn(mut stream: TcpStream, root: &Node) {
    let mut st = ConnState {
        fids: HashMap::new(),
        msize: 8192,
    };
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 16384];
    loop {
        // Drain every complete frame already buffered before reading,
        // like the TS data handler.
        while buf.len() >= 4 {
            let size = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
            if size < 7 || size > 1024 * 1024 {
                return; // socket.end()
            }
            if buf.len() < size {
                break;
            }
            let frame: Vec<u8> = buf.drain(..size).collect();
            let out = match dispatch(&mut st, root, &frame) {
                Ok(out) => out,
                Err(e) => {
                    // frame layout: size[4], type[1], tag[2].
                    let tag = if frame.len() >= 7 {
                        frame[5] as u16 | ((frame[6] as u16) << 8)
                    } else {
                        0
                    };
                    Some(rerror(tag, &e))
                }
            };
            if let Some(out) = out {
                if stream.write_all(&out).is_err() {
                    return;
                }
            }
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
}

fn dispatch(st: &mut ConnState, root: &Node, frame: &[u8]) -> Result<Option<Vec<u8>>, String> {
    let mut r = Reader::new(frame);
    r.u32(); // size
    let mtype = r.u8();
    let tag = r.u16();
    let out = match mtype {
        TVERSION => {
            let want = r.u32();
            r.str(); // version string, must be 9P2000; accept any
            st.msize = want.min(65536);
            let mut w = Writer::default();
            w.u32(st.msize).str("9P2000");
            msg(RVERSION, tag, &w.buf())
        }
        TAUTH => rerror(tag, "no authentication required"),
        TATTACH => {
            let fid = r.u32();
            let afid = r.u32();
            r.str();
            r.str();
            if afid != NOFID {
                return Ok(Some(rerror(tag, "unexpected afid")));
            }
            st.fids.insert(
                fid,
                Fid {
                    node: root.clone(),
                    opened: false,
                },
            );
            let mut w = Writer::default();
            w.qid(&qid_for(root));
            msg(RATTACH, tag, &w.buf())
        }
        TFLUSH => {
            r.u16();
            msg(RFLUSH, tag, &[])
        }
        TWALK => {
            let fid = r.u32();
            let newfid = r.u32();
            let nwname = r.u16();
            let mut names = Vec::new();
            for _ in 0..nwname {
                names.push(r.str());
            }
            let Some(from) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            if newfid != fid && st.fids.contains_key(&newfid) {
                return Ok(Some(rerror(tag, "fid in use")));
            }
            let mut node = from.node.clone();
            let mut qids = Vec::new();
            for name in &names {
                let Node::Dir(dir) = &node else {
                    return Ok(Some(rerror(tag, "not a directory")));
                };
                if name == ".." {
                    return Ok(Some(rerror(tag, "no parent walk")));
                }
                let Some(next) = (dir.get)(name)? else {
                    return Ok(Some(rerror(tag, "file does not exist")));
                };
                node = next;
                qids.push(qid_for(&node));
            }
            st.fids.insert(
                newfid,
                Fid {
                    node,
                    opened: false,
                },
            );
            let mut w = Writer::default();
            w.u16(qids.len() as u16);
            for q in &qids {
                w.qid(q);
            }
            msg(RWALK, tag, &w.buf())
        }
        TOPEN => {
            let fid = r.u32();
            let mode = r.u8();
            let Some(f) = st.fids.get_mut(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            let want_write = (mode & 3) == 1 || (mode & 3) == 2;
            if want_write {
                let writable = matches!(&f.node, Node::File(file) if file.write.is_some());
                if !writable {
                    return Ok(Some(rerror(tag, "permission denied")));
                }
            }
            if mode & OTRUNC != 0 {
                if let Node::File(file) = &f.node {
                    if let Some(truncate) = &file.truncate {
                        truncate()?;
                    }
                }
            }
            f.opened = true;
            let mut w = Writer::default();
            w.qid(&qid_for(&f.node)).u32(0);
            msg(ROPEN, tag, &w.buf())
        }
        TCREATE => {
            let fid = r.u32();
            let name = r.str();
            let perm = r.u32();
            r.u8(); // mode
            let Some(f) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            let create = match &f.node {
                Node::Dir(dir) => dir.create.clone(),
                Node::File(_) => None,
            };
            let Some(create) = create else {
                return Ok(Some(rerror(tag, "permission denied")));
            };
            if name.is_empty() || name.contains('/') {
                return Ok(Some(rerror(tag, "bad name")));
            }
            let node = create(&name, perm & DMDIR != 0)?;
            let qid = qid_for(&node);
            st.fids.insert(fid, Fid { node, opened: true });
            let mut w = Writer::default();
            w.qid(&qid).u32(0);
            msg(RCREATE, tag, &w.buf())
        }
        TREAD => {
            let fid = r.u32();
            let offset = r.u64();
            let count = r.u32();
            let Some(f) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            let max = (st.msize as i64 - 11).max(0) as u64;
            let n = (count as u64).min(max);
            let data = match &f.node {
                Node::Dir(dir) => {
                    let mut all = Vec::new();
                    for e in (dir.list)()? {
                        if let Some(child) = (dir.get)(&e.name)? {
                            all.extend_from_slice(&stat_of(&child)?);
                        }
                    }
                    slice(&all, offset, n)
                }
                Node::File(file) => {
                    let all = (file.read)(offset, n)?;
                    all[..(all.len() as u64).min(n) as usize].to_vec()
                }
            };
            let mut w = Writer::default();
            w.u32(data.len() as u32).raw(&data);
            msg(RREAD, tag, &w.buf())
        }
        TWRITE => {
            let fid = r.u32();
            let offset = r.u64();
            let count = r.u32();
            let data = r.raw(count as usize);
            let Some(f) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            let write = match &f.node {
                Node::File(file) => file.write.clone(),
                Node::Dir(_) => None,
            };
            let Some(write) = write else {
                return Ok(Some(rerror(tag, "permission denied")));
            };
            if offset != 0 {
                return Ok(Some(rerror(tag, "offset must be 0")));
            }
            let written = write(0, &data)?;
            let mut w = Writer::default();
            w.u32(written);
            msg(RWRITE, tag, &w.buf())
        }
        TCLUNK => {
            let fid = r.u32();
            st.fids.remove(&fid);
            msg(RCLUNK, tag, &[])
        }
        TREMOVE => {
            let fid = r.u32();
            let Some(f) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            let Some(remove) = f.node.remove_fn().cloned() else {
                return Ok(Some(rerror(tag, "permission denied")));
            };
            remove()?;
            st.fids.remove(&fid);
            msg(RREMOVE, tag, &[])
        }
        TSTAT => {
            let fid = r.u32();
            let Some(f) = st.fids.get(&fid) else {
                return Ok(Some(rerror(tag, "unknown fid")));
            };
            // Rstat carries the stat as a counted byte string: a u16
            // length prefix, then the stat itself. Omitting the prefix
            // went unnoticed because our own client never uses Tstat;
            // plan9port's 9p (ls/stat) caught it: convM2D then parses
            // the stat's inner size field as the outer length.
            let sb = stat_of(&f.node)?;
            let mut w = Writer::default();
            w.u16(sb.len() as u16).raw(&sb);
            msg(RSTAT, tag, &w.buf())
        }
        TWSTAT => rerror(tag, "wstat not supported"),
        _ => rerror(tag, "unknown message type"),
    };
    Ok(Some(out))
}

/// `all.slice(offset, offset + n)` with JS slice clamping. The TS goes
/// through Number(offset), so offsets past 2^53 lose precision before
/// slicing; any such offset is past the end either way.
fn slice(all: &[u8], offset: u64, n: u64) -> Vec<u8> {
    let start = (offset as usize).min(all.len());
    let end = offset.saturating_add(n).min(all.len() as u64) as usize;
    if end <= start {
        Vec::new()
    } else {
        all[start..end].to_vec()
    }
}

// ---------- client (sequential; one request at a time) ----------

pub struct NinePClient {
    sock: Option<TcpStream>,
    buf: Vec<u8>,
    tag: u16,
    next_fid: u32,
    msize: u32,
}

impl Default for NinePClient {
    fn default() -> Self {
        Self::new()
    }
}

impl NinePClient {
    pub fn new() -> Self {
        NinePClient {
            sock: None,
            buf: Vec::new(),
            tag: 1,
            next_fid: 1,
            msize: 8192,
        }
    }

    pub fn connect(&mut self, host: &str, port: u16) -> Result<(), String> {
        if self.sock.is_some() {
            return Ok(());
        }
        let sock = TcpStream::connect((host, port)).map_err(|e| e.to_string())?;
        self.sock = Some(sock);
        let mut w = Writer::default();
        w.u32(8192).str("9P2000");
        let body = self.call(TVERSION, &w.buf(), NOTAG)?;
        let mut r = Reader::new(&body);
        self.msize = r.u32();
        r.str();
        Ok(())
    }

    /// One request, one reply. Frames for other tags are dropped, as
    /// the TS drops waiter-less replies. Rerror is Err(ename).
    fn call(&mut self, mtype: u8, body: &[u8], tag: u16) -> Result<Vec<u8>, String> {
        let use_tag = if tag == NOTAG {
            NOTAG
        } else {
            self.tag = (self.tag + 1) % 0xfffe;
            if self.tag == 0 {
                self.tag = 1;
            }
            self.tag
        };
        let frame = msg(mtype, use_tag, body);
        let sock = self.sock.as_mut().ok_or("not connected")?;
        sock.write_all(&frame).map_err(|e| e.to_string())?;
        loop {
            while self.buf.len() >= 4 {
                let size = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]])
                    as usize;
                if size < 7 {
                    return Err("bad frame size".to_string());
                }
                if self.buf.len() < size {
                    break;
                }
                let frame: Vec<u8> = self.buf.drain(..size).collect();
                let mut r = Reader::new(&frame);
                r.u32();
                let rtype = r.u8();
                let rtag = r.u16();
                if rtag != use_tag {
                    continue;
                }
                if rtype == RERROR {
                    return Err(r.str());
                }
                return Ok(frame[7..].to_vec());
            }
            let mut chunk = [0u8; 16384];
            let sock = self.sock.as_mut().ok_or("not connected")?;
            match sock.read(&mut chunk) {
                Ok(0) => return Err("connection closed".to_string()),
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(e) => return Err(e.to_string()),
            }
        }
    }

    fn alloc_fid(&mut self) -> u32 {
        let fid = self.next_fid;
        self.next_fid += 1;
        fid
    }

    pub fn attach(&mut self) -> Result<u32, String> {
        let fid = self.alloc_fid();
        let mut w = Writer::default();
        w.u32(fid).u32(NOFID).str("user").str("");
        let body = self.call(TATTACH, &w.buf(), 0)?;
        Reader::new(&body).qid();
        Ok(fid)
    }

    pub fn walk(&mut self, fid: u32, names: &[&str]) -> Result<u32, String> {
        let newfid = self.alloc_fid();
        let mut w = Writer::default();
        w.u32(fid).u32(newfid).u16(names.len() as u16);
        for n in names {
            w.str(n);
        }
        let body = self.call(TWALK, &w.buf(), 0)?;
        let mut r = Reader::new(&body);
        let n = r.u16();
        for _ in 0..n {
            r.qid();
        }
        Ok(newfid)
    }

    pub fn open(&mut self, fid: u32, mode: u8) -> Result<(), String> {
        let mut w = Writer::default();
        w.u32(fid).u8(mode);
        let body = self.call(TOPEN, &w.buf(), 0)?;
        let mut r = Reader::new(&body);
        r.qid();
        r.u32();
        Ok(())
    }

    pub fn create(&mut self, fid: u32, name: &str, is_dir: bool) -> Result<(), String> {
        let mut w = Writer::default();
        w.u32(fid)
            .str(name)
            .u32(if is_dir { DMDIR } else { 0o644 })
            .u8(0);
        let body = self.call(TCREATE, &w.buf(), 0)?;
        let mut r = Reader::new(&body);
        r.qid();
        r.u32();
        Ok(())
    }

    pub fn read(&mut self, fid: u32, offset: u64, count: u32) -> Result<Vec<u8>, String> {
        let mut w = Writer::default();
        w.u32(fid).u64(offset).u32(count);
        let body = self.call(TREAD, &w.buf(), 0)?;
        let mut r = Reader::new(&body);
        let n = r.u32();
        Ok(r.raw(n as usize))
    }

    pub fn write(&mut self, fid: u32, data: &[u8]) -> Result<u32, String> {
        let mut w = Writer::default();
        w.u32(fid).u64(0).u32(data.len() as u32).raw(data);
        let body = self.call(TWRITE, &w.buf(), 0)?;
        Ok(Reader::new(&body).u32())
    }

    pub fn clunk(&mut self, fid: u32) -> Result<(), String> {
        let mut w = Writer::default();
        w.u32(fid);
        self.call(TCLUNK, &w.buf(), 0)?;
        Ok(())
    }

    pub fn remove(&mut self, fid: u32) -> Result<(), String> {
        let mut w = Writer::default();
        w.u32(fid);
        self.call(TREMOVE, &w.buf(), 0)?;
        Ok(())
    }

    fn split(path: &str) -> Vec<&str> {
        path.split('/').filter(|s| !s.is_empty()).collect()
    }

    pub fn read_file(&mut self, path: &str) -> Result<String, String> {
        let root = self.attach()?;
        let result = (|| {
            let parts = Self::split(path);
            let fid = if parts.is_empty() {
                root
            } else {
                self.walk(root, &parts)?
            };
            let inner = (|| {
                self.open(fid, 0)?;
                let mut off = 0u64;
                let mut chunks = Vec::new();
                loop {
                    let b = self.read(fid, off, 8192)?;
                    if b.is_empty() {
                        break;
                    }
                    off += b.len() as u64;
                    chunks.extend_from_slice(&b);
                    // No short-read break: the server caps a read at
                    // msize-11 (8181 with the default 8192 msize), so a
                    // full first chunk is shorter than the 8192
                    // requested. Only a zero-length read means EOF;
                    // otherwise a >8181-byte file truncates.
                }
                Ok(String::from_utf8_lossy(&chunks).into_owned())
            })();
            let _ = self.clunk(fid);
            inner
        })();
        let _ = self.clunk(root);
        result
    }

    pub fn write_file(&mut self, path: &str, text: &str) -> Result<(), String> {
        let mut parts = Self::split(path);
        let name = parts.pop().unwrap_or("");
        let root = self.attach()?;
        let result = (|| {
            let dir = if parts.is_empty() {
                root
            } else {
                self.walk(root, &parts)?
            };
            let inner = (|| {
                let fid = self.walk(dir, &[name])?;
                let written = (|| {
                    self.open(fid, 1)?;
                    self.write(fid, text.as_bytes())?;
                    Ok(())
                })();
                let _ = self.clunk(fid);
                written
            })();
            let _ = self.clunk(dir);
            inner
        })();
        let _ = self.clunk(root);
        result
    }

    pub fn list_dir(&mut self, path: &str) -> Result<Vec<DirEntry>, String> {
        let root = self.attach()?;
        let result = (|| {
            let parts = Self::split(path);
            let fid = if parts.is_empty() {
                root
            } else {
                self.walk(root, &parts)?
            };
            let inner = (|| {
                self.open(fid, 0)?;
                let raw = self.read(fid, 0, 65536)?;
                let mut out = Vec::new();
                let mut r = Reader::new(&raw);
                while r.pos < raw.len() {
                    let size = r.u16() as usize;
                    let start = r.pos;
                    r.u16(); // type
                    r.u32(); // dev
                    r.qid();
                    let mode = r.u32();
                    r.u32();
                    r.u32(); // atime mtime
                    r.u64(); // length
                    let name = r.str();
                    r.str();
                    r.str();
                    r.str();
                    r.pos = start + size;
                    out.push(DirEntry {
                        name,
                        is_dir: mode & DMDIR != 0,
                    });
                }
                Ok(out)
            })();
            let _ = self.clunk(fid);
            inner
        })();
        let _ = self.clunk(root);
        result
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        self.create_path(path, true)
    }

    pub fn create_file(&mut self, path: &str) -> Result<(), String> {
        self.create_path(path, false)
    }

    fn create_path(&mut self, path: &str, is_dir: bool) -> Result<(), String> {
        let mut parts = Self::split(path);
        let name = parts.pop().unwrap_or("");
        let root = self.attach()?;
        let result = (|| {
            let dir = if parts.is_empty() {
                root
            } else {
                self.walk(root, &parts)?
            };
            let inner = self.create(dir, name, is_dir);
            let _ = self.clunk(dir);
            inner
        })();
        let _ = self.clunk(root);
        result
    }

    pub fn close(&mut self) {
        if let Some(sock) = self.sock.take() {
            let _ = sock.shutdown(std::net::Shutdown::Both);
        }
    }
}

/// `parseNinePAddr`: split at the last colon; an empty host is
/// loopback. The TS quirks carry over: no colon at all slices the host
/// to all-but-the-last character and parses the whole string as the
/// port (`Number(...)`, NaN when unparseable — here `f64::NAN`).
pub fn parse_ninep_addr(addr: &str) -> (String, f64) {
    let chars: Vec<char> = addr.chars().collect();
    match addr.rfind(':') {
        Some(i) => {
            let host = &addr[..i];
            let host = if host.is_empty() { "127.0.0.1" } else { host };
            (host.to_string(), js_number_str(&addr[i + 1..]))
        }
        None => {
            // i = -1: slice(0, -1) drops the last char (UTF-16 unit in
            // JS; a char here), slice(0) is the whole string.
            let host: String = chars[..chars.len().saturating_sub(1)].iter().collect();
            let host = if host.is_empty() {
                "127.0.0.1".to_string()
            } else {
                host
            };
            (host, js_number_str(addr))
        }
    }
}

fn js_number_str(s: &str) -> f64 {
    crate::fetch::js_number(&serde_json::Value::String(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    fn text_node(name: &str, path: &str, text: &str) -> Node {
        let text = text.to_string();
        let read_text = text.clone();
        Node::File(FileNode {
            name: name.to_string(),
            path: path.to_string(),
            len: Arc::new(move || Ok(text.len() as u64)),
            read: Arc::new(move |off, count| {
                let b = read_text.as_bytes();
                Ok(slice(b, off, count))
            }),
            write: None,
            truncate: None,
            remove: None,
            mtime: Arc::new(|| 1_700_000_000_000),
        })
    }

    /// A small writable tree: /hello (read-only), /note (writable,
    /// truncatable, removable), /sub/inner, /big (20_000 bytes).
    fn test_tree() -> (DirNode, Arc<Mutex<String>>) {
        let note = Arc::new(Mutex::new("first".to_string()));
        let note_len = Arc::clone(&note);
        let note_read = Arc::clone(&note);
        let note_write = Arc::clone(&note);
        let note_trunc = Arc::clone(&note);
        let created = Arc::new(Mutex::new(Vec::<String>::new()));
        let created_list = Arc::clone(&created);
        let created_get = Arc::clone(&created);
        let created_create = Arc::clone(&created);
        let root = DirNode {
            name: String::new(),
            path: "/".to_string(),
            list: Arc::new(move || {
                let mut entries = vec![
                    DirEntry {
                        name: "hello".into(),
                        is_dir: false,
                    },
                    DirEntry {
                        name: "note".into(),
                        is_dir: false,
                    },
                    DirEntry {
                        name: "sub".into(),
                        is_dir: true,
                    },
                    DirEntry {
                        name: "big".into(),
                        is_dir: false,
                    },
                ];
                for name in created_list.lock().unwrap().iter() {
                    entries.push(DirEntry {
                        name: name.clone(),
                        is_dir: false,
                    });
                }
                Ok(entries)
            }),
            get: Arc::new(move |name| {
                let (note_len, note_read, note_write, note_trunc) = (
                    Arc::clone(&note_len),
                    Arc::clone(&note_read),
                    Arc::clone(&note_write),
                    Arc::clone(&note_trunc),
                );
                let node = match name {
                    "hello" => Some(text_node("hello", "/hello", "hi there")),
                    "note" => Some(Node::File(FileNode {
                        name: "note".into(),
                        path: "/note".into(),
                        len: Arc::new(move || Ok(note_len.lock().unwrap().len() as u64)),
                        read: Arc::new(move |off, count| {
                            let text = note_read.lock().unwrap().clone();
                            Ok(slice(text.as_bytes(), off, count))
                        }),
                        write: Some(Arc::new(move |_, data| {
                            *note_write.lock().unwrap() =
                                String::from_utf8_lossy(data).into_owned();
                            Ok(data.len() as u32)
                        })),
                        truncate: Some(Arc::new(move || {
                            note_trunc.lock().unwrap().clear();
                            Ok(())
                        })),
                        remove: Some(Arc::new(|| Ok(()))),
                        mtime: Arc::new(|| 1_700_000_000_000),
                    })),
                    "sub" => Some(Node::Dir(DirNode {
                        name: "sub".into(),
                        path: "/sub".into(),
                        list: Arc::new(|| {
                            Ok(vec![DirEntry {
                                name: "inner".into(),
                                is_dir: false,
                            }])
                        }),
                        get: Arc::new(|name| {
                            Ok(if name == "inner" {
                                Some(text_node("inner", "/sub/inner", "deep"))
                            } else {
                                None
                            })
                        }),
                        create: None,
                        remove: None,
                        mtime: Arc::new(|| 1_700_000_000_000),
                    })),
                    "big" => Some(text_node("big", "/big", &"x".repeat(20_000))),
                    other if created_get.lock().unwrap().iter().any(|n| n == other) => {
                        Some(text_node(other, &format!("/{other}"), "made"))
                    }
                    _ => None,
                };
                Ok(node)
            }),
            create: Some(Arc::new(move |name, _is_dir| {
                created_create.lock().unwrap().push(name.to_string());
                Ok(text_node(name, &format!("/{name}"), "made"))
            })),
            remove: None,
            mtime: Arc::new(|| 1_700_000_000_000),
        };
        (root, note)
    }

    fn client(port: u16) -> NinePClient {
        let mut c = NinePClient::new();
        c.connect("127.0.0.1", port).unwrap();
        c
    }

    #[test]
    fn fnv_and_qid_match_ts() {
        // FNV-1a 64 of "/" and "/threads", computed from the TS fnv().
        assert_eq!(fnv("/"), 0xaf63_a24c_8601_89fe);
        assert_eq!(fnv(""), 0xcbf2_9ce4_8422_2325);
        let dir = Node::Dir(DirNode {
            name: "threads".into(),
            path: "/threads".into(),
            list: Arc::new(|| Ok(vec![])),
            get: Arc::new(|_| Ok(None)),
            create: None,
            remove: None,
            mtime: Arc::new(|| 0),
        });
        assert_eq!(qid_for(&dir).qtype, QTDIR);
        assert_eq!(qid_for(&dir).vers, 0);
    }

    #[test]
    fn stat_layout() {
        let node = text_node("hello", "/hello", "hi there");
        let sb = stat_of(&node).unwrap();
        let mut r = Reader::new(&sb);
        let size = r.u16() as usize;
        assert_eq!(size, sb.len() - 2);
        assert_eq!(r.u16(), 0); // type
        assert_eq!(r.u32(), 0); // dev
        let qid = r.qid();
        assert_eq!(qid.qtype, QTFILE);
        assert_eq!(r.u32(), 0o644);
        assert_eq!(r.u32(), 1_700_000_000); // atime
        assert_eq!(r.u32(), 1_700_000_000); // mtime
        assert_eq!(r.u64(), 8);
        assert_eq!(r.str(), "hello");
        assert_eq!(r.str(), "user");
        assert_eq!(r.str(), "user");
        assert_eq!(r.str(), "");
        assert_eq!(r.pos, sb.len());
    }

    #[test]
    fn client_round_trip() {
        let (root, note) = test_tree();
        let server = serve_ninep(root, "127.0.0.1", 0).unwrap();
        let mut c = client(server.port);
        let names: Vec<String> = c
            .list_dir("/")
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["hello", "note", "sub", "big"]);
        let sub = c.list_dir("/sub").unwrap();
        assert_eq!(
            sub,
            [DirEntry {
                name: "inner".into(),
                is_dir: false
            }]
        );
        assert_eq!(c.read_file("/hello").unwrap(), "hi there");
        assert_eq!(c.read_file("/sub/inner").unwrap(), "deep");
        // >8181 bytes: read_file must loop past the msize cap.
        assert_eq!(c.read_file("/big").unwrap().len(), 20_000);
        // Writable file replaces the whole value.
        c.write_file("/note", "second").unwrap();
        assert_eq!(*note.lock().unwrap(), "second");
        assert_eq!(c.read_file("/note").unwrap(), "second");
        // Read-only file refuses write-open.
        assert_eq!(
            c.write_file("/hello", "nope").unwrap_err(),
            "permission denied"
        );
        // Create lands in the listing.
        c.create_file("/made.txt").unwrap();
        assert_eq!(c.read_file("/made.txt").unwrap(), "made");
        c.close();
        server.stop();
    }

    #[test]
    fn raw_protocol_errors_and_quirks() {
        let (root, note) = test_tree();
        let server = serve_ninep(root, "127.0.0.1", 0).unwrap();
        let mut sock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        let send = |sock: &mut TcpStream, mtype: u8, tag: u16, body: &[u8]| -> (u8, Vec<u8>) {
            sock.write_all(&msg(mtype, tag, body)).unwrap();
            let mut head = [0u8; 4];
            sock.read_exact(&mut head).unwrap();
            let size = u32::from_le_bytes(head) as usize;
            let mut rest = vec![0u8; size - 4];
            sock.read_exact(&mut rest).unwrap();
            (rest[0], rest[3..].to_vec())
        };
        let err_text = |body: &[u8]| Reader::new(body).str();

        // Tversion caps msize at 65536.
        let mut w = Writer::default();
        w.u32(1_000_000).str("9P2000");
        let (t, body) = send(&mut sock, TVERSION, NOTAG, &w.buf());
        assert_eq!(t, RVERSION);
        let mut r = Reader::new(&body);
        assert_eq!(r.u32(), 65536);
        assert_eq!(r.str(), "9P2000");

        // Tauth / Twstat / unknown type.
        let (t, body) = send(&mut sock, TAUTH, 1, &[]);
        assert_eq!(
            (t, err_text(&body).as_str()),
            (RERROR, "no authentication required")
        );
        let (t, body) = send(&mut sock, TWSTAT, 2, &[]);
        assert_eq!(
            (t, err_text(&body).as_str()),
            (RERROR, "wstat not supported")
        );
        let (t, body) = send(&mut sock, 99, 3, &[]);
        assert_eq!(
            (t, err_text(&body).as_str()),
            (RERROR, "unknown message type")
        );

        // Attach with an afid is refused; a clean attach works.
        let mut w = Writer::default();
        w.u32(1).u32(7).str("user").str("");
        let (t, body) = send(&mut sock, TATTACH, 4, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "unexpected afid"));
        let mut w = Writer::default();
        w.u32(1).u32(NOFID).str("user").str("");
        let (t, _) = send(&mut sock, TATTACH, 5, &w.buf());
        assert_eq!(t, RATTACH);

        // Walk failures: missing file, "..", fid in use, unknown fid —
        // and a failed walk leaves newfid unset.
        let walk = |sock: &mut TcpStream, fid: u32, newfid: u32, names: &[&str]| {
            let mut w = Writer::default();
            w.u32(fid).u32(newfid).u16(names.len() as u16);
            for n in names {
                w.str(n);
            }
            send(sock, TWALK, 6, &w.buf())
        };
        let (t, body) = walk(&mut sock, 1, 2, &["nope"]);
        assert_eq!(
            (t, err_text(&body).as_str()),
            (RERROR, "file does not exist")
        );
        let mut w = Writer::default();
        w.u32(2);
        let (t, body) = send(&mut sock, TSTAT, 7, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "unknown fid"));
        let (t, body) = walk(&mut sock, 1, 2, &[".."]);
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "no parent walk"));
        let (t, _) = walk(&mut sock, 1, 2, &["hello"]);
        assert_eq!(t, RWALK);
        let (t, body) = walk(&mut sock, 1, 2, &["note"]);
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "fid in use"));
        let (t, body) = walk(&mut sock, 2, 3, &["deeper"]);
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "not a directory"));

        // Tstat carries the u16 length prefix.
        let mut w = Writer::default();
        w.u32(2);
        let (t, body) = send(&mut sock, TSTAT, 8, &w.buf());
        assert_eq!(t, RSTAT);
        let mut r = Reader::new(&body);
        assert_eq!(r.u16() as usize, body.len() - 2);

        // Write at a nonzero offset is refused; offset 0 replaces.
        let (t, _) = walk(&mut sock, 1, 4, &["note"]);
        assert_eq!(t, RWALK);
        let mut w = Writer::default();
        w.u32(4).u64(3).u32(1).raw(b"x");
        let (t, body) = send(&mut sock, TWRITE, 9, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "offset must be 0"));

        // OTRUNC on open truncates even in read mode (TS order).
        let mut w = Writer::default();
        w.u32(4).u8(OTRUNC);
        let (t, _) = send(&mut sock, TOPEN, 10, &w.buf());
        assert_eq!(t, ROPEN);
        assert_eq!(*note.lock().unwrap(), "");

        // Tremove on a node without remove is denied; with, it clunks.
        let mut w = Writer::default();
        w.u32(2);
        let (t, body) = send(&mut sock, TREMOVE, 11, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "permission denied"));
        let mut w = Writer::default();
        w.u32(4);
        let (t, _) = send(&mut sock, TREMOVE, 12, &w.buf());
        assert_eq!(t, RREMOVE);
        let mut w = Writer::default();
        w.u32(4);
        let (t, body) = send(&mut sock, TSTAT, 13, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "unknown fid"));

        // Create with a bad name; create in a file.
        let mut w = Writer::default();
        w.u32(1).str("a/b").u32(0o644).u8(0);
        let (t, body) = send(&mut sock, TCREATE, 14, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "bad name"));
        let mut w = Writer::default();
        w.u32(2).str("x").u32(0o644).u8(0);
        let (t, body) = send(&mut sock, TCREATE, 15, &w.buf());
        assert_eq!((t, err_text(&body).as_str()), (RERROR, "permission denied"));

        // Flush and clunk of an unknown fid both succeed.
        let mut w = Writer::default();
        w.u16(42);
        let (t, _) = send(&mut sock, TFLUSH, 16, &w.buf());
        assert_eq!(t, RFLUSH);
        let mut w = Writer::default();
        w.u32(999);
        let (t, _) = send(&mut sock, TCLUNK, 17, &w.buf());
        assert_eq!(t, RCLUNK);

        drop(sock);
        server.stop();
    }

    #[test]
    fn oversize_frame_closes_connection() {
        let (root, _) = test_tree();
        let server = serve_ninep(root, "127.0.0.1", 0).unwrap();
        let mut sock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
        sock.write_all(&2_000_000u32.to_le_bytes()).unwrap();
        let mut b = [0u8; 1];
        assert_eq!(sock.read(&mut b).unwrap(), 0);
        drop(sock);
        server.stop();
    }

    #[test]
    fn parse_addr_quirks() {
        assert_eq!(
            parse_ninep_addr("127.0.0.1:9006"),
            ("127.0.0.1".into(), 9006.0)
        );
        assert_eq!(parse_ninep_addr(":9006"), ("127.0.0.1".into(), 9006.0));
        assert_eq!(parse_ninep_addr("host: 9006 "), ("host".into(), 9006.0));
        // No colon: host is all-but-last-char, port is Number(whole).
        assert_eq!(parse_ninep_addr("9006"), ("900".into(), 9006.0));
        let (host, port) = parse_ninep_addr("example.com");
        assert_eq!(host, "example.co");
        assert!(port.is_nan());
    }
}

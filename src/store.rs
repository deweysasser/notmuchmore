//! The index: one SQLite database holding relations and full text (§4, §12).

use crate::error::{Error, IoContext, Result};
use crate::lock::{Lock, open_shared};
use crate::message::{COLUMNS, Doc};
use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Tags are bytes, as in notmuch, so that a dump always round-trips.
pub type Tag = Vec<u8>;
pub type MessageId = i64;

const FILE_NAME: &str = "notmuchmore.db";
const SCHEMA_VERSION: i64 = 2;

/// `message.ghost`: referenced but never seen. `file.id` order is file order
/// (IDX-16). Tags, files, properties and words belong to real messages only.
/// `message_ts` and `file_dir` hold all that searching needs, since reading
/// the wide `message` rows is what takes time. `ref.ord` keeps References order, for finding ancestors.
///
/// AUTOINCREMENT: an ID is never used again, because commands choose messages
/// in one transaction and change them in a later one.
///
/// `message.stale`: the files no longer match the indexed text, or there are
/// none left. Kept in the database so that the work can stop at any time.
/// `file.hash` is of the contents, `file.stamp` detects another file under the
/// same name (0 if the name cannot be reused).
const SCHEMA: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value) WITHOUT ROWID;
CREATE TABLE config(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE message(
    id INTEGER PRIMARY KEY AUTOINCREMENT, mid TEXT UNIQUE NOT NULL, legacy TEXT, thread INTEGER NOT NULL,
    ghost INTEGER NOT NULL, ts INTEGER NOT NULL DEFAULT 0, sender TEXT NOT NULL DEFAULT '',
    author TEXT NOT NULL DEFAULT '', subject TEXT NOT NULL DEFAULT '',
    lastmod INTEGER NOT NULL DEFAULT 0, parent INTEGER, stale INTEGER NOT NULL DEFAULT 0);
CREATE INDEX message_stale ON message(id) WHERE stale = 1;
CREATE INDEX message_thread ON message(thread);
CREATE INDEX message_ts ON message(ts, id, thread) WHERE ghost = 0;
CREATE INDEX message_lastmod ON message(lastmod) WHERE ghost = 0;
CREATE INDEX message_legacy ON message(legacy) WHERE legacy IS NOT NULL;
CREATE TABLE ref(
    msg INTEGER NOT NULL, target INTEGER NOT NULL, ord INTEGER NOT NULL,
    PRIMARY KEY(msg, target)) WITHOUT ROWID;
CREATE INDEX ref_target ON ref(target);
CREATE TABLE dir(
    id INTEGER PRIMARY KEY AUTOINCREMENT, path BLOB UNIQUE NOT NULL, folder BLOB NOT NULL,
    parent INTEGER, mtime INTEGER);
CREATE INDEX dir_folder ON dir(folder);
CREATE INDEX dir_parent ON dir(parent);
CREATE TABLE file(
    id INTEGER PRIMARY KEY AUTOINCREMENT, msg INTEGER NOT NULL, dir INTEGER NOT NULL,
    name BLOB NOT NULL, hash INTEGER NOT NULL, stamp INTEGER NOT NULL DEFAULT 0,
    UNIQUE(dir, name));
CREATE INDEX file_msg ON file(msg);
CREATE INDEX file_dir ON file(dir, msg);
CREATE TABLE tagname(id INTEGER PRIMARY KEY, name BLOB UNIQUE NOT NULL);
CREATE TABLE tag(tag INTEGER NOT NULL, msg INTEGER NOT NULL, PRIMARY KEY(tag, msg)) WITHOUT ROWID;
CREATE INDEX tag_msg ON tag(msg);
CREATE TABLE property(
    msg INTEGER NOT NULL, key TEXT NOT NULL, value TEXT NOT NULL,
    PRIMARY KEY(msg, key, value)) WITHOUT ROWID;
";

/// Bound on the indexed text of one message, in bytes per column. SQLite
/// refuses values over 1e9 bytes, and that error would come back on every run.
const MAX_MERGED: usize = 4 * crate::text::MAX_TEXT;

pub struct Store {
    conn: Connection,
    lock: Lock,
    dir: PathBuf,
}

/// What adding a file did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Added {
    New(MessageId),
    /// Another file of a known message.
    Duplicate(MessageId),
    /// Already recorded, by an earlier or concurrent run.
    Known,
}

/// What removing a file did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Removed {
    /// The message has other files.
    File(MessageId),
    Message,
    Unknown,
}

/// A mail file: directory relative to the mail root, and name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FilePath {
    pub dir: Vec<u8>,
    pub name: Vec<u8>,
}

impl FilePath {
    pub fn under(&self, root: &Path) -> PathBuf {
        use std::os::unix::ffi::OsStrExt;
        let mut p = root.to_owned();
        if !self.dir.is_empty() {
            p.push(std::ffi::OsStr::from_bytes(&self.dir));
        }
        p.push(std::ffi::OsStr::from_bytes(&self.name));
        p
    }
}

fn new_uuid() -> Result<String> {
    let mut b = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .at("/dev/urandom")?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: Vec<String> = b.iter().map(|x| format!("{x:02x}")).collect();
    Ok(format!(
        "{}-{}-{}-{}-{}",
        h[..4].concat(),
        h[4..6].concat(),
        h[6..8].concat(),
        h[8..10].concat(),
        h[10..].concat()
    ))
}

/// Directory without a trailing `cur` or `new`, as `folder:` sees it.
fn folder_of(dir: &[u8]) -> &[u8] {
    match dir {
        b"cur" | b"new" => b"",
        _ => dir
            .strip_suffix(b"/cur")
            .or_else(|| dir.strip_suffix(b"/new"))
            .unwrap_or(dir),
    }
}

/// A write-ahead log up to this size stays when the index is closed.
const SMALL_LOG: u64 = 1 << 20;

/// Closing the last connection would copy the log into the database and
/// delete it, which makes a single tag change wait for the disk five times
/// instead of once. The log is as durable as the database, and the next
/// connection reads it.
impl Drop for Store {
    fn drop(&mut self) {
        let log = self.dir.join(format!("{FILE_NAME}-wal"));
        let small = std::fs::metadata(log).is_ok_and(|m| m.len() <= SMALL_LOG);
        // If this fails, closing is only slower.
        let _ = self
            .conn
            .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, small);
    }
}

impl Store {
    /// Whether there is an index to open. A file without tables is not one:
    /// its creation was cut short, and [`Store::create`] can finish it.
    pub fn exists(dir: &Path) -> bool {
        // On any other trouble say yes, so that opening it reports the cause.
        dir.join(FILE_NAME).is_file()
            && Self::connect(dir).map_or(true, |s| s.has_tables().unwrap_or(true))
    }

    fn has_tables(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name = 'meta')",
            [],
            |r| r.get(0),
        )?)
    }

    /// Opens the index, creating it if needed.
    pub fn create(dir: &Path) -> Result<Self> {
        if !dir.is_dir() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .at(dir)?;
        }
        // SQLite gives its other files the mode of this one.
        open_shared(dir, FILE_NAME)?;
        let mut store = Self::connect(dir)?;
        let guard = store.lock.acquire()?;
        if !store.has_tables()? {
            store
                .conn
                .execute_batch("PRAGMA page_size = 8192; PRAGMA journal_mode = WAL;")?;
            let tx = store
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(SCHEMA)?;
            // SQL keywords cannot be column names, hence the c_ prefix.
            let columns = COLUMNS.map(|c| format!("c_{c}")).join(", ");
            tx.execute_batch(&format!(
                "CREATE VIRTUAL TABLE fts USING fts5({columns}, content='', contentless_delete=1, tokenize='pretok');
                 INSERT INTO fts(fts, rank) VALUES('hashsize', {});",
                64 << 20
            ))?;
            let set = "INSERT INTO meta VALUES(?, ?)";
            tx.execute(set, params!["version", SCHEMA_VERSION])?;
            tx.execute(set, params!["uuid", new_uuid()?])?;
            tx.execute(set, params!["revision", 0])?;
            tx.execute(set, params!["thread", 0])?;
            tx.commit()?;
        }
        // Only for speed, so databases without it are not another version.
        store
            .conn
            .execute_batch("CREATE INDEX IF NOT EXISTS file_hash ON file(msg, hash)")?;
        drop(guard);
        store.check_version()?;
        Ok(store)
    }

    /// Opens an existing index.
    pub fn open(dir: &Path) -> Result<Self> {
        let missing = || {
            Error::msg(format!(
                "Error: no database in {}. Run 'notmuchmore new' to create one.",
                dir.display()
            ))
        };
        if !dir.join(FILE_NAME).is_file() {
            return Err(missing());
        }
        let store = Self::connect(dir)?;
        if !store.has_tables()? {
            return Err(missing());
        }
        store.check_version()?;
        Ok(store)
    }

    fn connect(dir: &Path) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let conn = Connection::open_with_flags(dir.join(FILE_NAME), flags)?;
        conn.busy_timeout(Duration::from_secs(30))?;
        fts5_pretok::register(&conn)?;
        crate::set::register(&conn)?;
        // FULL: a committed tag change survives power loss (TXN-5).
        conn.execute_batch(
            "PRAGMA synchronous = FULL; PRAGMA cache_size = -262144; PRAGMA wal_autocheckpoint = 20000;",
        )?;
        conn.set_prepared_statement_cache_capacity(64);
        Ok(Store {
            conn,
            lock: Lock::open(dir)?,
            dir: dir.to_owned(),
        })
    }

    fn check_version(&self) -> Result<()> {
        let v: i64 = meta(&self.conn, "version")?;
        if v == SCHEMA_VERSION {
            Ok(())
        } else {
            Err(Error::msg(format!(
                "Error: the database in {} has format {v}; this program needs {SCHEMA_VERSION}.",
                self.dir.display()
            )))
        }
    }

    /// Runs `f` in one write transaction. On error nothing is kept.
    pub fn write<T>(&mut self, f: impl FnOnce(&mut Tx) -> Result<T>) -> Result<T> {
        let _guard = self.lock.acquire()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Read under the lock: another process may have moved them (TXN-12).
        let mut tx = Tx {
            revision: meta(&tx, "revision")?,
            thread: meta(&tx, "thread")?,
            tx,
            lock: &self.lock,
            tags: HashMap::new(),
            dirs: HashMap::new(),
            relinked: BTreeSet::new(),
        };
        let out = f(&mut tx)?;
        tx.split_threads()?;
        let set = "UPDATE meta SET value = ?2 WHERE key = ?1 AND value <> ?2";
        tx.tx.execute(set, params!["revision", tx.revision])?;
        tx.tx.execute(set, params!["thread", tx.thread])?;
        tx.tx.commit()?;
        Ok(out)
    }

    /// Runs `f` against one unchanging snapshot (TXN-1).
    pub fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let tx = self.conn.unchecked_transaction()?;
        let out = f(&tx)?;
        tx.finish()?;
        Ok(out)
    }

    fn copy_to(&self, file: &Path) -> Result<()> {
        let name = file
            .to_str()
            .ok_or_else(|| Error::msg("Error: the backup path must be valid UTF-8."))?;
        self.conn.execute("VACUUM INTO ?", [name])?;
        std::fs::File::open(file)
            .and_then(|f| f.sync_all())
            .at(file)
    }

    /// Rebuilds the database without unused space. Others can go on reading.
    /// With `backup`, first saves a copy in a new directory (CMD-5).
    pub fn compact(&mut self, backup: Option<&Path>) -> Result<()> {
        let _guard = self.lock.acquire()?;
        if let Some(dir) = backup {
            std::fs::DirBuilder::new().mode(0o700).create(dir).at(dir)?;
            let file = dir.join(FILE_NAME);
            self.copy_to(&file).inspect_err(|_| {
                // Part of a copy must not look like a backup.
                let _ = std::fs::remove_file(&file);
                let _ = std::fs::remove_dir(dir);
            })?;
            std::fs::File::open(dir)
                .and_then(|d| d.sync_all())
                .at(dir)?;
        }
        self.conn.execute_batch(
            "INSERT INTO fts(fts) VALUES('optimize'); VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        Ok(())
    }

    /// (UUID, revision).
    pub fn revision(&self) -> Result<(String, i64)> {
        self.read(revision)
    }

    /// The `new.ignore` setting that directory records were made with.
    pub fn ignored(&self) -> Result<Option<String>> {
        self.read(|c| {
            Ok(
                c.query_row("SELECT value FROM meta WHERE key = 'ignore'", [], |r| {
                    r.get(0)
                })
                .optional()?,
            )
        })
    }

    pub fn config(&self) -> Result<BTreeMap<String, String>> {
        self.read(|c| {
            let mut q = c.prepare("SELECT key, value FROM config")?;
            let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
    }
}

/// (UUID, revision).
pub fn revision(c: &Connection) -> Result<(String, i64)> {
    Ok((meta(c, "uuid")?, meta(c, "revision")?))
}

fn meta<T: rusqlite::types::FromSql>(c: &Connection, key: &str) -> Result<T> {
    Ok(c.query_row("SELECT value FROM meta WHERE key = ?", [key], |r| r.get(0))?)
}

/// How queries and output write a thread.
pub fn thread_name(id: i64) -> String {
    format!("{id:016x}")
}

/// Every file of a message, in stable order.
pub fn files_of(c: &Connection, msg: MessageId) -> Result<Vec<FilePath>> {
    let mut q = c.prepare_cached(
        "SELECT dir.path, file.name FROM file JOIN dir ON dir.id = file.dir WHERE msg = ? ORDER BY file.id",
    )?;
    let rows = q.query_map([msg], |r| {
        Ok(FilePath {
            dir: r.get(0)?,
            name: r.get(1)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// The first message after `after` whose text does not match its files.
pub fn next_stale(c: &Connection, after: MessageId) -> Result<Option<MessageId>> {
    Ok(
        c.prepare_cached("SELECT id FROM message WHERE stale = 1 AND id > ? ORDER BY id LIMIT 1")?
            .query_row([after], |r| r.get(0))
            .optional()?,
    )
}

pub fn tags_of(c: &Connection, msg: MessageId) -> Result<BTreeSet<Tag>> {
    let mut q = c.prepare_cached(
        "SELECT name FROM tag JOIN tagname ON tagname.id = tag.tag WHERE msg = ?",
    )?;
    let rows = q.query_map([msg], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// Finds a message by its ID, or else by notmuch's hashed form (RST-6).
pub fn find(c: &Connection, mid: &str) -> Result<Option<MessageId>> {
    for sql in [
        "SELECT id FROM message WHERE mid = ? AND ghost = 0",
        "SELECT id FROM message WHERE legacy = ? AND ghost = 0",
    ] {
        if let Some(id) = c
            .prepare_cached(sql)?
            .query_row([mid], |r| r.get(0))
            .optional()?
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// A write transaction.
#[allow(clippy::struct_field_names)]
pub struct Tx<'a> {
    tx: Transaction<'a>,
    lock: &'a Lock,
    revision: i64,
    thread: i64,
    tags: HashMap<Tag, i64>,
    dirs: HashMap<Vec<u8>, i64>,
    /// Messages whose thread may have come apart. Checked before the commit,
    /// once for each thread.
    relinked: BTreeSet<MessageId>,
}

impl std::ops::Deref for Tx<'_> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.tx
    }
}

impl Tx<'_> {
    /// Whether another writer is waiting. Long jobs should then commit (TXN-9).
    pub fn wanted(&self) -> bool {
        self.lock.wanted()
    }

    fn touch(&mut self, msg: MessageId) -> Result<()> {
        self.revision += 1;
        self.prepare_cached("UPDATE message SET lastmod = ? WHERE id = ?")?
            .execute([self.revision, msg])?;
        Ok(())
    }

    /// The record for a directory, creating it and its parents.
    pub fn dir(&mut self, path: &[u8]) -> Result<i64> {
        if let Some(&id) = self.dirs.get(path) {
            return Ok(id);
        }
        let found = self
            .prepare_cached("SELECT id FROM dir WHERE path = ?")?
            .query_row([path], |r| r.get(0))
            .optional()?;
        let id = if let Some(id) = found {
            id
        } else {
            let parent = match path.iter().rposition(|&b| b == b'/') {
                _ if path.is_empty() => None,
                Some(n) => Some(self.dir(&path[..n])?),
                None => Some(self.dir(b"")?),
            };
            self.prepare_cached("INSERT INTO dir(path, folder, parent) VALUES(?, ?, ?)")?
                .execute(params![path, folder_of(path), parent])?;
            self.last_insert_rowid()
        };
        self.dirs.insert(path.to_owned(), id);
        Ok(id)
    }

    /// Records that a directory is fully indexed as of `mtime`.
    pub fn set_dir_mtime(&mut self, path: &[u8], mtime: Option<i64>) -> Result<()> {
        let id = self.dir(path)?;
        self.prepare_cached("UPDATE dir SET mtime = ? WHERE id = ?")?
            .execute(params![mtime, id])?;
        Ok(())
    }

    /// Records the `new.ignore` setting in use.
    pub fn set_ignored(&mut self, list: &str) -> Result<()> {
        self.execute("INSERT OR REPLACE INTO meta VALUES('ignore', ?)", [list])?;
        Ok(())
    }

    /// Forgets a directory and everything under it, but for files and what
    /// leads to them.
    pub fn remove_dir(&mut self, path: &[u8]) -> Result<()> {
        self.dirs.clear();
        let mut below = path.to_owned();
        below.push(b'/');
        let mut end = path.to_owned();
        end.push(b'/' + 1);
        self.execute(
            "DELETE FROM dir WHERE (path = ?1 OR (path >= ?2 AND path < ?3))
             AND NOT EXISTS(SELECT 1 FROM file JOIN dir AS d ON d.id = file.dir
                 WHERE d.path = dir.path OR (d.path >= CAST(dir.path || '/' AS BLOB)
                     AND d.path < CAST(dir.path || '0' AS BLOB)))",
            params![path, below, end],
        )?;
        Ok(())
    }

    /// Adds a file. For [`Added::New`] everything but tags is stored.
    pub fn add_file(&mut self, path: &FilePath, doc: &Doc) -> Result<Added> {
        let dir = self.dir(&path.dir)?;
        let known: bool = self
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM file WHERE dir = ? AND name = ?)")?
            .query_row(params![dir, path.name], |r| r.get(0))?;
        if known {
            return Ok(Added::Known);
        }
        let row: Option<(i64, bool)> = self
            .prepare_cached("SELECT id, ghost FROM message WHERE mid = ?")?
            .query_row([&doc.mid], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let duplicate = matches!(row, Some((_, false)));
        let id = self.link(row.map(|r| r.0), doc, duplicate)?;
        if duplicate && !self.has_contents(id, doc.hash)? {
            self.set_stale(id)?;
        }
        self.prepare_cached("INSERT INTO file(msg, dir, name, hash) VALUES(?, ?, ?, ?)")?
            .execute(params![id, dir, path.name, doc.hash])?;
        if !duplicate {
            self.prepare_cached(
                "UPDATE message SET ghost = 0, legacy = ?, ts = ?, sender = ?, author = ?, subject = ? WHERE id = ?",
            )?
            .execute(params![doc.legacy, doc.timestamp, doc.from, doc.author, doc.subject, id])?;
            self.insert_text(id, &doc.columns)?;
        }
        self.touch(id)?;
        Ok(if duplicate {
            Added::Duplicate(id)
        } else {
            Added::New(id)
        })
    }

    /// Whether the message has a file with these contents.
    fn has_contents(&self, msg: MessageId, hash: i64) -> Result<bool> {
        Ok(self
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM file WHERE msg = ? AND hash = ?)")?
            .query_row([msg, hash], |r| r.get(0))?)
    }

    /// The contents of the first file, which supplies the cached headers.
    fn first_contents(&self, msg: MessageId) -> Result<Option<i64>> {
        Ok(self
            .prepare_cached("SELECT hash FROM file WHERE msg = ? ORDER BY id LIMIT 1")?
            .query_row([msg], |r| r.get(0))
            .optional()?)
    }

    /// Notes that the text no longer matches the files.
    fn set_stale(&self, msg: MessageId) -> Result<()> {
        self.prepare_cached("UPDATE message SET stale = 1 WHERE id = ?")?
            .execute([msg])?;
        Ok(())
    }

    pub fn is_stale(&self, msg: MessageId) -> Result<bool> {
        Ok(self
            .prepare_cached("SELECT stale FROM message WHERE id = ?")?
            .query_row([msg], |r| r.get(0))?)
    }

    /// Remembers which file has this name.
    pub fn set_stamp(&mut self, path: &FilePath, stamp: i64) -> Result<()> {
        let dir = self.dir(&path.dir)?;
        self.prepare_cached("UPDATE file SET stamp = ? WHERE dir = ? AND name = ?")?
            .execute(params![stamp, dir, path.name])?;
        Ok(())
    }

    /// Takes note of new contents under a known name. With `Some`, returns
    /// whether it is still the same message; if not, or with `None`, the name
    /// is taken from the old message, which is left stale and maybe without
    /// files until it is known whether they moved.
    pub fn replace_file(&mut self, path: &FilePath, doc: Option<&Doc>) -> Result<bool> {
        let dir = self.dir(&path.dir)?;
        let row: Option<(i64, i64, i64, String)> = self
            .prepare_cached(
                "SELECT file.id, msg, hash, mid FROM file JOIN message ON message.id = msg WHERE dir = ? AND name = ?",
            )?
            .query_row(params![dir, path.name], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()?;
        let Some((file, msg, hash, mid)) = row else {
            return Ok(false);
        };
        let same = doc.filter(|d| d.mid == mid);
        match same {
            Some(d) => self.execute("UPDATE file SET hash = ? WHERE id = ?", [d.hash, file])?,
            None => self.execute("DELETE FROM file WHERE id = ?", [file])?,
        };
        if same.is_none_or(|d| d.hash != hash) {
            self.set_stale(msg)?;
            self.touch(msg)?;
        }
        Ok(same.is_some())
    }

    /// Joins a message to everything it refers to (THR-2, THR-3), creating
    /// ghosts, and creating the message itself if `row` is `None`.
    fn link(&mut self, row: Option<i64>, doc: &Doc, duplicate: bool) -> Result<i64> {
        let thread_of = |tx: &Self, id: i64| -> Result<i64> {
            Ok(tx
                .prepare_cached("SELECT thread FROM message WHERE id = ?")?
                .query_row([id], |r| r.get(0))?)
        };
        let mut threads = BTreeSet::new();
        if let Some(id) = row {
            threads.insert(thread_of(self, id)?);
        }
        let mut targets: Vec<Option<(i64, i64)>> = Vec::with_capacity(doc.refs.len());
        for mid in &doc.refs {
            let found = self
                .prepare_cached("SELECT id, thread FROM message WHERE mid = ?")?
                .query_row([mid], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            threads.extend(found.map(|(_, t): (i64, i64)| t));
            targets.push(found);
        }
        let thread = if let Some(lowest) = threads.pop_first() {
            lowest
        } else {
            self.thread += 1;
            self.thread
        };
        for other in threads {
            self.prepare_cached("UPDATE message SET thread = ? WHERE thread = ?")?
                .execute([thread, other])?;
        }
        let ghost = |tx: &Self, mid: &str| -> Result<i64> {
            tx.prepare_cached("INSERT INTO message(mid, thread, ghost) VALUES(?, ?, 1)")?
                .execute(params![mid, thread])?;
            Ok(tx.last_insert_rowid())
        };
        let id = match row {
            Some(id) => id,
            None => ghost(self, &doc.mid)?,
        };
        let offset: i64 = if duplicate {
            self.prepare_cached("SELECT ifnull(max(ord) + 1, 0) FROM ref WHERE msg = ?")?
                .query_row([id], |r| r.get(0))?
        } else {
            0
        };
        let mut parent = None;
        for (n, (mid, target)) in doc.refs.iter().zip(targets).enumerate() {
            let target = match target {
                Some((t, _)) => t,
                None => ghost(self, mid)?,
            };
            if doc.parent.as_ref() == Some(mid) {
                parent = Some(target);
            }
            self.prepare_cached("INSERT OR IGNORE INTO ref(msg, target, ord) VALUES(?, ?, ?)")?
                .execute([id, target, offset + n as i64])?;
        }
        if !duplicate {
            self.prepare_cached("UPDATE message SET parent = ? WHERE id = ?")?
                .execute(params![parent, id])?;
        }
        Ok(id)
    }

    fn insert_text(&self, msg: MessageId, columns: &[String; 7]) -> Result<()> {
        let mut q = self.prepare_cached("INSERT INTO fts(rowid, c_body, c_from, c_to, c_subject, c_attachment, c_mimetype, c_header) VALUES(?, ?, ?, ?, ?, ?, ?, ?)")?;
        let c = columns;
        q.execute(params![msg, c[0], c[1], c[2], c[3], c[4], c[5], c[6]])?;
        Ok(())
    }

    /// Rebuilds a message's text from all of its files (IDX-14, IDX-17). The
    /// first one supplies the cached headers.
    pub fn replace_text(&mut self, msg: MessageId, docs: &[Doc]) -> Result<()> {
        let Some(first) = docs.first() else {
            return Ok(());
        };
        let mut merged = first.columns.clone();
        for doc in &docs[1..] {
            for (all, one) in merged.iter_mut().zip(&doc.columns) {
                if all != one && !one.is_empty() && all.len() + one.len() <= MAX_MERGED {
                    if !all.is_empty() {
                        all.push_str("\x1d\x1f");
                    }
                    all.push_str(one);
                }
            }
        }
        self.prepare_cached("DELETE FROM fts WHERE rowid = ?")?
            .execute([msg])?;
        self.insert_text(msg, &merged)?;
        self.prepare_cached(
            "UPDATE message SET stale = 0, ts = ?, sender = ?, author = ?, subject = ? WHERE id = ?",
        )?
        .execute(params![
            first.timestamp,
            first.from,
            first.author,
            first.subject,
            msg
        ])?;
        Ok(())
    }

    /// Whether removing this file would remove its message, and with it the
    /// message's tags. `None` if the file is not recorded.
    pub fn is_last_file(&self, path: &FilePath) -> Result<Option<bool>> {
        Ok(self
            .prepare_cached(
                "SELECT NOT EXISTS(SELECT 1 FROM file AS o WHERE o.msg = f.msg AND o.id <> f.id)
                 FROM file AS f JOIN dir ON dir.id = f.dir WHERE dir.path = ? AND f.name = ?",
            )?
            .query_row(params![path.dir, path.name], |r| r.get(0))
            .optional()?)
    }

    /// Removes a file, and its message if it was the last one (NEW-7).
    pub fn remove_file(&mut self, path: &FilePath) -> Result<Removed> {
        let row: Option<(i64, i64, i64)> = self
            .prepare_cached(
                "SELECT file.id, msg, hash FROM file JOIN dir ON dir.id = file.dir WHERE dir.path = ? AND name = ?",
            )?
            .query_row(params![path.dir, path.name], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((file, msg, hash)) = row else {
            return Ok(Removed::Unknown);
        };
        let first = self.first_contents(msg)?;
        self.execute("DELETE FROM file WHERE id = ?", [file])?;
        if self.has_files(msg)? {
            if self.first_contents(msg)? != first || !self.has_contents(msg, hash)? {
                self.set_stale(msg)?;
            }
            self.touch(msg)?;
            return Ok(Removed::File(msg));
        }
        self.remove_message(msg)?;
        Ok(Removed::Message)
    }

    pub fn has_files(&self, msg: MessageId) -> Result<bool> {
        Ok(self
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM file WHERE msg = ?)")?
            .query_row([msg], |r| r.get(0))?)
    }

    /// Removes a message that has no files left.
    pub fn remove_message(&mut self, msg: MessageId) -> Result<()> {
        self.revision += 1;
        for sql in [
            "DELETE FROM fts WHERE rowid = ?",
            "DELETE FROM tag WHERE msg = ?",
            "DELETE FROM property WHERE msg = ?",
        ] {
            self.execute(sql, [msg])?;
        }
        let targets = self.unlink(msg)?;
        self.execute(
            "UPDATE message SET ghost = 1, legacy = NULL, ts = 0, sender = '', author = '', subject = '',
             lastmod = 0, parent = NULL, stale = 0 WHERE id = ?",
            [msg],
        )?;
        self.remove_ghosts(targets.into_iter().chain([msg]))
    }

    /// Forgets what a message refers to, and returns that.
    fn unlink(&self, msg: MessageId) -> Result<Vec<i64>> {
        let mut q = self.prepare_cached("DELETE FROM ref WHERE msg = ? RETURNING target")?;
        Ok(q.query_map([msg], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }

    /// Removes those of these ghosts that nothing refers to any more.
    fn remove_ghosts(&self, ids: impl Iterator<Item = i64>) -> Result<()> {
        for id in ids {
            self.execute(
                "DELETE FROM message WHERE id = ?1 AND ghost = 1 AND NOT EXISTS(SELECT 1 FROM ref WHERE target = ?1)",
                [id],
            )?;
        }
        Ok(())
    }

    /// Makes a message refer to exactly what its files do now, and splits its
    /// thread if that no longer holds together (IDX-18).
    pub fn relink(&mut self, msg: MessageId, docs: &[Doc]) -> Result<()> {
        let mut want: Vec<&String> = Vec::new();
        let mut seen = HashSet::new();
        for mid in docs.iter().flat_map(|d| &d.refs) {
            if seen.insert(mid) {
                want.push(mid);
            }
        }
        let (have, parent): (Vec<String>, Option<String>) = {
            let mut q = self.prepare_cached(
                "SELECT mid FROM ref JOIN message ON message.id = target WHERE msg = ? ORDER BY ord",
            )?;
            let have = q
                .query_map([msg], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let mut q = self.prepare_cached(
                "SELECT p.mid FROM message AS m JOIN message AS p ON p.id = m.parent WHERE m.id = ?",
            )?;
            (have, q.query_row([msg], |r| r.get(0)).optional()?)
        };
        let same_parent = parent.as_ref() == docs.first().and_then(|d| d.parent.as_ref());
        if same_parent && have.iter().eq(want) {
            return Ok(());
        }
        let old = self.unlink(msg)?;
        for (n, doc) in docs.iter().enumerate() {
            self.link(Some(msg), doc, n > 0)?;
        }
        self.remove_ghosts(old.into_iter())?;
        self.relinked.insert(msg);
        Ok(())
    }

    fn split_threads(&mut self) -> Result<()> {
        let mut threads = BTreeSet::new();
        for msg in std::mem::take(&mut self.relinked) {
            // It may have been removed since.
            let thread: Option<i64> = self
                .prepare_cached("SELECT thread FROM message WHERE id = ?")?
                .query_row([msg], |r| r.get(0))
                .optional()?;
            threads.extend(thread);
        }
        threads.into_iter().try_for_each(|t| self.split_thread(t))
    }

    /// Gives each unconnected part of a thread its own number. The largest
    /// keeps the old one.
    fn split_thread(&mut self, thread: i64) -> Result<()> {
        let mut near: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
        {
            let mut q = self.prepare_cached("SELECT id FROM message WHERE thread = ?")?;
            for id in q.query_map([thread], |r| r.get(0))? {
                near.insert(id?, Vec::new());
            }
            let mut q = self.prepare_cached(
                "SELECT msg, target FROM ref JOIN message ON message.id = msg WHERE thread = ?",
            )?;
            for edge in q.query_map([thread], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (a, b) = edge?;
                near.entry(a).or_default().push(b);
                near.entry(b).or_default().push(a);
            }
        }
        let mut parts: Vec<Vec<i64>> = Vec::new();
        while let Some((id, next)) = near.pop_first() {
            let mut part = vec![id];
            let mut todo = next;
            while let Some(id) = todo.pop() {
                if let Some(next) = near.remove(&id) {
                    part.push(id);
                    todo.extend(next);
                }
            }
            parts.push(part);
        }
        parts.sort_by_key(|p| std::cmp::Reverse(p.len()));
        for part in parts.iter().skip(1) {
            self.thread += 1;
            for id in part {
                self.prepare_cached("UPDATE message SET thread = ? WHERE id = ?")?
                    .execute([self.thread, *id])?;
            }
        }
        Ok(())
    }

    /// Whether a name is recorded, for any message.
    pub fn is_known(&self, path: &FilePath) -> Result<bool> {
        Ok(self.is_last_file(path)?.is_some())
    }

    /// Records a rename within the mail store.
    pub fn rename_file(&mut self, from: &FilePath, to: &FilePath) -> Result<()> {
        let (old, new) = (self.dir(&from.dir)?, self.dir(&to.dir)?);
        self.prepare_cached("UPDATE file SET dir = ?, name = ? WHERE dir = ? AND name = ?")?
            .execute(params![new, to.name, old, from.name])?;
        Ok(())
    }

    fn tag_id(&mut self, tag: &[u8]) -> Result<i64> {
        if let Some(&id) = self.tags.get(tag) {
            return Ok(id);
        }
        self.prepare_cached("INSERT OR IGNORE INTO tagname(name) VALUES(?)")?
            .execute([tag])?;
        let id = self
            .prepare_cached("SELECT id FROM tagname WHERE name = ?")?
            .query_row([tag], |r| r.get(0))?;
        self.tags.insert(tag.to_owned(), id);
        Ok(id)
    }

    /// Makes a message's tags exactly `want`. Returns whether anything
    /// changed; if not, the revision stays as it was (DAT-4).
    pub fn set_tags(&mut self, msg: MessageId, want: &BTreeSet<Tag>) -> Result<bool> {
        let have = tags_of(self, msg)?;
        if have == *want {
            return Ok(false);
        }
        for tag in want.difference(&have) {
            let id = self.tag_id(tag)?;
            self.prepare_cached("INSERT INTO tag(tag, msg) VALUES(?, ?)")?
                .execute([id, msg])?;
        }
        for tag in have.difference(want) {
            let id = self.tag_id(tag)?;
            self.prepare_cached("DELETE FROM tag WHERE tag = ? AND msg = ?")?
                .execute([id, msg])?;
        }
        self.touch(msg)?;
        Ok(true)
    }

    /// Replaces or, with `add`, extends a message's properties.
    pub fn set_properties(
        &mut self,
        msg: MessageId,
        props: &[(String, String)],
        add: bool,
    ) -> Result<()> {
        if !add {
            self.execute("DELETE FROM property WHERE msg = ?", [msg])?;
        }
        for (k, v) in props {
            self.prepare_cached("INSERT OR IGNORE INTO property VALUES(?, ?, ?)")?
                .execute(params![msg, k, v])?;
        }
        self.touch(msg)
    }

    /// Removes the properties that describe how a message was indexed, and
    /// counts it as changed (IDX-18).
    pub fn reset_index_properties(&mut self, msg: MessageId) -> Result<()> {
        self.prepare_cached("DELETE FROM property WHERE msg = ? AND key GLOB 'index.*'")?
            .execute([msg])?;
        self.touch(msg)
    }

    /// Stores a setting in the database, or removes it if the value is empty.
    pub fn set_config(&mut self, key: &str, value: &str) -> Result<()> {
        if value.is_empty() {
            self.execute("DELETE FROM config WHERE key = ?", [key])?;
        } else {
            self.execute("INSERT OR REPLACE INTO config VALUES(?, ?)", [key, value])?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::format_collect, clippy::format_push_string)] // building test input
pub(crate) mod tests {
    use super::*;
    use crate::text::Tokenizer;

    pub(crate) fn file(dir: &str, name: &str) -> FilePath {
        FilePath {
            dir: dir.into(),
            name: name.into(),
        }
    }

    fn doc(mid: &str, refs: &[&str], body: &str) -> Doc {
        let mut d = Doc {
            mid: mid.into(),
            refs: refs.iter().map(std::string::ToString::to_string).collect(),
            parent: refs.last().map(std::string::ToString::to_string),
            ..Doc::default()
        };
        Tokenizer::new().index(body, &mut d.columns[0]);
        d
    }

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::create(&dir.path().join("idx")).unwrap();
        (dir, s)
    }

    fn add(s: &mut Store, name: &str, d: &Doc) -> Added {
        s.write(|tx| tx.add_file(&file("in/cur", name), d)).unwrap()
    }

    /// Message IDs grouped by thread, without ghosts.
    fn threads(s: &Store) -> BTreeSet<BTreeSet<String>> {
        s.read(|c| {
            let mut q = c.prepare("SELECT thread, mid FROM message WHERE ghost = 0")?;
            let mut out: BTreeMap<i64, BTreeSet<String>> = BTreeMap::new();
            for row in q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (t, m) = row?;
                out.entry(t).or_default().insert(m);
            }
            Ok(out.into_values().collect())
        })
        .unwrap()
    }

    fn number(s: &Store, sql: &str) -> i64 {
        s.read(|c| Ok(c.query_row(sql, [], |r| r.get(0))?)).unwrap()
    }

    fn matches(s: &Store, word: &str) -> i64 {
        number(
            s,
            &format!("SELECT count(*) FROM fts WHERE fts MATCH '\"{word}\x1f\"'"),
        )
    }

    fn permutations(n: usize) -> Vec<Vec<usize>> {
        if n == 0 {
            return vec![vec![]];
        }
        permutations(n - 1)
            .into_iter()
            .flat_map(|p| {
                (0..n).map(move |i| {
                    let mut q = p.clone();
                    q.insert(i, n - 1);
                    q
                })
            })
            .collect()
    }

    #[test]
    fn thread_result_independent_of_order() {
        // a <- b <- c joined through ghosts; d and e share only a missing ancestor.
        let docs = [
            doc("a", &[], ""),
            doc("b", &["a", "gone1"], ""),
            doc("c", &["gone1"], ""),
            doc("d", &["gone2"], ""),
            doc("e", &["gone2"], ""),
        ];
        let set = |v: &[&str]| {
            v.iter()
                .map(std::string::ToString::to_string)
                .collect::<BTreeSet<_>>()
        };
        let want = BTreeSet::from([set(&["a", "b", "c"]), set(&["d", "e"])]);
        let (_dir, mut s) = store();
        for order in permutations(docs.len()) {
            s.write(|tx| {
                for &i in &order {
                    tx.add_file(&file("x", &docs[i].mid), &docs[i])?;
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(threads(&s), want, "{order:?}");
            s.write(|tx| {
                for d in &docs {
                    assert_eq!(tx.remove_file(&file("x", &d.mid))?, Removed::Message);
                }
                Ok(())
            })
            .unwrap();
            assert_eq!(
                number(&s, "SELECT count(*) FROM message"),
                0,
                "ghosts cleaned up"
            );
            assert_eq!(number(&s, "SELECT count(*) FROM ref"), 0);
        }
    }

    #[test]
    fn merge_keeps_lowest_thread() {
        let (_dir, mut s) = store();
        add(&mut s, "1", &doc("a", &[], ""));
        add(&mut s, "2", &doc("b", &[], ""));
        add(&mut s, "3", &doc("c", &["b", "a"], ""));
        assert_eq!(
            number(
                &s,
                "SELECT group_concat(DISTINCT thread) = '1' FROM message"
            ),
            1
        );
    }

    #[test]
    fn ghost_left_when_referenced() {
        let (_dir, mut s) = store();
        add(&mut s, "1", &doc("a", &[], "alpha"));
        add(&mut s, "2", &doc("b", &["a"], ""));
        s.write(|tx| tx.remove_file(&file("in/cur", "1"))).unwrap();
        assert_eq!(matches(&s, "alpha"), 0);
        assert_eq!(number(&s, "SELECT ghost FROM message WHERE mid = 'a'"), 1);
        assert!(matches!(
            add(&mut s, "1", &doc("a", &[], "alpha")),
            Added::New(_)
        ));
        assert_eq!(threads(&s).len(), 1);
    }

    #[test]
    fn duplicate_text_merged_and_removed() {
        let (_dir, mut s) = store();
        let (one, two) = (doc("a", &[], "alpha"), doc("a", &["r"], "beta"));
        let Added::New(id) = add(&mut s, "1", &one) else {
            panic!()
        };
        assert_eq!(add(&mut s, "2", &two), Added::Duplicate(id));
        assert_eq!(add(&mut s, "2", &two), Added::Known);
        s.write(|tx| tx.replace_text(id, &[one.clone(), two]))
            .unwrap();
        assert_eq!(
            (
                matches(&s, "alpha"),
                matches(&s, "beta"),
                matches(&s, "alpha\x1fbeta")
            ),
            (1, 1, 0)
        );
        s.write(|tx| {
            assert_eq!(tx.is_last_file(&file("in/cur", "2"))?, Some(false));
            assert_eq!(tx.remove_file(&file("in/cur", "2"))?, Removed::File(id));
            assert_eq!(tx.is_last_file(&file("in/cur", "1"))?, Some(true));
            assert_eq!(tx.is_last_file(&file("in/cur", "9"))?, None);
            tx.replace_text(id, &[one])
        })
        .unwrap();
        assert_eq!((matches(&s, "alpha"), matches(&s, "beta")), (1, 0));
    }

    #[test]
    fn no_op_tag_keeps_revision() {
        let (_dir, mut s) = store();
        let Added::New(id) = add(&mut s, "1", &doc("a", &[], "")) else {
            panic!()
        };
        let tags = BTreeSet::from([b"x".to_vec(), vec![0xff, b' ']]);
        assert!(s.write(|tx| tx.set_tags(id, &tags)).unwrap());
        let before = s.revision().unwrap();
        assert!(!s.write(|tx| tx.set_tags(id, &tags)).unwrap());
        assert_eq!(s.revision().unwrap(), before);
        assert_eq!(s.read(|c| tags_of(c, id)).unwrap(), tags);
    }

    #[test]
    fn failed_write_leaves_nothing() {
        let (_dir, mut s) = store();
        let before = s.revision().unwrap();
        let r: Result<()> = s.write(|tx| {
            tx.add_file(&file("x", "1"), &doc("a", &[], ""))?;
            Err(Error::msg("stop"))
        });
        assert!(r.is_err());
        assert_eq!(s.revision().unwrap(), before);
        assert_eq!(number(&s, "SELECT count(*) FROM message"), 0);
        assert!(
            matches!(add(&mut s, "1", &doc("a", &[], "")), Added::New(_)),
            "lock released"
        );
    }

    #[test]
    fn directories() {
        let (_dir, mut s) = store();
        s.write(|tx| {
            tx.add_file(&file("a/b/cur", "1"), &doc("m", &[], ""))?;
            tx.dir(b"a/b2")?;
            tx.remove_dir(b"a/b")?;
            Ok(())
        })
        .unwrap();
        let all = "SELECT group_concat(CAST(path AS TEXT), ',') = ?1 FROM (SELECT path FROM dir ORDER BY path)";
        let is = |want: &str| {
            s.read(|c| Ok(c.query_row(all, [want], |r| r.get::<_, bool>(0))?))
                .unwrap()
        };
        // Nothing above a folder with files goes either.
        assert!(is(",a,a/b,a/b/cur,a/b2"));
        assert_eq!(folder_of(b"a/cur"), b"a");
        assert_eq!(folder_of(b"new"), b"");
        assert_eq!(folder_of(b"a/xcur"), b"a/xcur");
    }

    #[test]
    fn reopen_and_find() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, mut s) = store();
        let long = "x".repeat(200);
        let mut d = doc(&long, &["ghost"], "");
        d.legacy = crate::header::legacy_id(&long);
        let Added::New(id) = add(&mut s, "1", &d) else {
            panic!()
        };
        let uuid = s.revision().unwrap().0;
        drop(s);
        let s = Store::open(&dir.path().join("idx")).unwrap();
        assert_eq!(s.revision().unwrap().0, uuid);
        let find = |m: &str| s.read(|c| find(c, m)).unwrap();
        assert_eq!(find(&long), Some(id));
        assert_eq!(find(&d.legacy.unwrap()), Some(id));
        assert_eq!(find("ghost"), None);
        assert!(Store::open(dir.path()).is_err());
        assert!(
            !dir.path().join("lock.next").exists(),
            "opening creates nothing"
        );
        // `new` was killed after creating the file, before the first commit.
        std::fs::write(dir.path().join(FILE_NAME), "").unwrap();
        assert!(!Store::exists(dir.path()));
        let e = Store::open(dir.path()).err().unwrap().to_string();
        assert!(e.contains("no database"), "{e}");
        Store::create(dir.path()).unwrap();
        assert!(Store::exists(dir.path()) && Store::open(dir.path()).is_ok());
        assert_eq!(
            std::fs::metadata(dir.path().join("idx"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[test]
    fn index_is_private_in_a_shared_directory() {
        use std::os::unix::fs::PermissionsExt;
        // notmuch creates .notmuch with mode 0755, and we may share it.
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut s = Store::create(dir.path()).unwrap();
        add(&mut s, "1", &doc("a", &[], "secret"));
        let mut seen = 0;
        for f in std::fs::read_dir(dir.path()).unwrap().flatten() {
            assert_eq!(
                f.metadata().unwrap().permissions().mode() & 0o077,
                0,
                "{:?}",
                f.file_name()
            );
            seen += 1;
        }
        assert_eq!(seen, 5, "database, WAL, shared memory and two locks");
    }

    #[test]
    fn ids_are_never_reused() {
        let (_dir, mut s) = store();
        let Added::New(old) = add(&mut s, "1", &doc("a", &[], "")) else {
            panic!()
        };
        s.write(|tx| {
            tx.set_properties(old, &[("k".into(), "v".into())], true)?;
            tx.remove_file(&file("in/cur", "1"))
        })
        .unwrap();
        assert_eq!(number(&s, "SELECT count(*) FROM property"), 0);
        // A tag change that chose `a` before this must not reach `b`.
        assert_ne!(add(&mut s, "2", &doc("b", &[], "")), Added::New(old));
    }

    #[test]
    fn commits_survive_power_loss() {
        let (_dir, s) = store();
        assert_eq!(number(&s, "PRAGMA synchronous"), 2);
    }

    #[test]
    fn a_small_log_stays_and_a_big_one_does_not() {
        let (dir, mut s) = store();
        let log = dir.path().join("idx").join(format!("{FILE_NAME}-wal"));
        let reopen = || Store::open(&dir.path().join("idx")).unwrap();
        drop(reopen());
        add(&mut s, "1", &doc("a", &[], "alpha"));
        drop(s);
        let mut s = reopen();
        assert_eq!(matches(&s, "alpha"), 1);
        add(&mut s, "2", &doc("b", &[], ""));
        drop(s);
        assert!(log.exists());
        let mut s = reopen();
        let words: String = (0..200_000).map(|i| format!("w{i} ")).collect();
        add(&mut s, "3", &doc("c", &[], &words));
        drop(s);
        assert!(!log.exists());
        assert_eq!(matches(&reopen(), "w1"), 1);
    }
}

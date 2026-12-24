//! Compares the mail store with the database (§6.1, §6.2).

use crate::error::{Error, IoContext, Result};
use crate::store::FilePath;
use regex::bytes::Regex;
use rusqlite::{Connection, OptionalExtension};
use std::collections::BTreeSet;
use std::fs::Metadata;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

/// A directory changed this recently may change again without its mtime
/// moving, on file systems that store whole seconds (NEW-5).
const SETTLED: i64 = 2_000_000_000;
/// The same, for the finer clock of the check for moves during a scan.
const TICK: i64 = 10_000_000;

/// `new.ignore` (NEW-11).
#[derive(Default)]
pub struct Ignore {
    names: BTreeSet<Vec<u8>>,
    regexes: Vec<Regex>,
}

impl Ignore {
    pub fn new(entries: &[String]) -> Result<Self> {
        let mut out = Ignore::default();
        for e in entries {
            match e.strip_prefix('/').and_then(|r| r.strip_suffix('/')) {
                Some(re) => {
                    out.regexes.push(Regex::new(re).map_err(|err| {
                        Error::msg(format!("Error: bad regex in new.ignore: {err}"))
                    })?)
                }
                None => {
                    out.names.insert(e.clone().into_bytes());
                }
            }
        }
        Ok(out)
    }

    fn skips(&self, path: &[u8], name: &[u8]) -> bool {
        self.names.contains(name) || self.regexes.iter().any(|r| r.is_match(path))
    }
}

/// A directory as it was just before it was read.
#[derive(Debug, Clone)]
pub struct DirState {
    pub path: Vec<u8>,
    pub mtime: i64,
    read_at: i64,
}

impl DirState {
    /// The mtime to remember, if a later change is sure to alter it.
    pub fn settled_mtime(&self) -> Option<i64> {
        (self.mtime + SETTLED < self.read_at).then_some(self.mtime)
    }

    /// Whether files may have come or gone since this was recorded.
    fn may_have_changed(&self, root: &Path) -> bool {
        let now = std::fs::metadata(join(root, &self.path)).map(|m| mtime(&m));
        now.ok() != Some(self.mtime) || self.mtime + TICK >= self.read_at
    }
}

#[derive(Debug, Default)]
pub struct Scan {
    pub added: Vec<FilePath>,
    pub removed: Vec<FilePath>,
    /// Directories whose contents were compared, for storing their mtime.
    pub listed: Vec<DirState>,
    pub gone_dirs: Vec<Vec<u8>>,
    /// Things that could not be read.
    pub errors: Vec<Error>,
    /// Files seen, if every directory was listed.
    pub files: usize,
    all: Vec<DirState>,
}

impl Scan {
    /// Whether a file could have moved between directories mid-scan, so that
    /// it was seen in neither. Then nothing may be treated as deleted.
    pub fn moves_possible(&self, root: &Path) -> bool {
        self.all.iter().any(|d| d.may_have_changed(root))
    }
}

pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64)
}

fn mtime(m: &Metadata) -> i64 {
    m.mtime() * 1_000_000_000 + m.mtime_nsec()
}

fn join(root: &Path, rel: &[u8]) -> PathBuf {
    if rel.is_empty() {
        root.to_owned()
    } else {
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
}

fn child(dir: &[u8], name: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        name.to_owned()
    } else {
        [dir, b"/", name].concat()
    }
}

/// Directories above the current one, to detect symlink cycles (NEW-13).
struct Above {
    id: (u64, u64),
    parent: Option<Rc<Above>>,
}

fn is_cycle(id: (u64, u64), mut above: Option<&Rc<Above>>) -> bool {
    while let Some(a) = above {
        if a.id == id {
            return true;
        }
        above = a.parent.as_ref();
    }
    false
}

/// Scans the store. With `full`, stored mtimes are not trusted.
pub fn scan(c: &Connection, root: &Path, ignore: &Ignore, full: bool) -> Result<Scan> {
    let mut out = Scan::default();
    let mut stack: Vec<(Vec<u8>, Option<Rc<Above>>)> = vec![(Vec::new(), None)];
    while let Some((path, above)) = stack.pop() {
        let abs = join(root, &path);
        let read_at = now();
        let meta = match std::fs::metadata(&abs).at(&abs) {
            Ok(m) => m,
            Err(e) if path.is_empty() => return Err(e),
            Err(e) => {
                out.errors.push(e);
                continue;
            }
        };
        let id = (meta.dev(), meta.ino());
        if is_cycle(id, above.as_ref()) {
            out.errors
                .push(Error::msg(format!("{}: symbolic link loop", abs.display())));
            continue;
        }
        let here = Rc::new(Above { id, parent: above });
        let state = DirState {
            path: path.clone(),
            mtime: mtime(&meta),
            read_at,
        };
        out.all.push(state.clone());

        let known: Option<(i64, Option<i64>)> = c
            .prepare_cached("SELECT id, mtime FROM dir WHERE path = ?")?
            .query_row([&path], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let children: BTreeSet<Vec<u8>> = match known {
            None => BTreeSet::new(),
            Some((id, _)) => c
                .prepare_cached("SELECT path FROM dir WHERE parent = ?")?
                .query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        };
        if !full && known.is_some_and(|(_, m)| m == Some(state.mtime)) {
            stack.extend(children.into_iter().rev().map(|p| (p, Some(here.clone()))));
            continue;
        }

        let mut names: Vec<(Vec<u8>, std::fs::FileType)> = Vec::new();
        let listing = std::fs::read_dir(&abs).and_then(|entries| {
            for e in entries {
                let e = e?;
                names.push((e.file_name().into_vec(), e.file_type()?));
            }
            Ok(())
        });
        if let Err(e) = listing.at(&abs) {
            out.errors.push(e);
            continue;
        }
        // A fixed order, so that thread IDs and file order are repeatable.
        names.sort_by(|a, b| a.0.cmp(&b.0));
        let is_maildir = names.iter().any(|(n, _)| n == b"cur" || n == b"new");

        let mut files: BTreeSet<Vec<u8>> = match known {
            None => BTreeSet::new(),
            Some((id, _)) => c
                .prepare_cached("SELECT name FROM file WHERE dir = ?")?
                .query_map([id], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?,
        };
        let mut gone = children;
        let mut complete = true;
        let mut subdirs = Vec::new();
        for (name, kind) in names {
            let rel = child(&path, &name);
            let was_file = files.remove(&name);
            let was_dir = gone.remove(&rel);
            if (path.is_empty() && name == b".notmuch") || ignore.skips(&rel, &name) {
                continue;
            }
            let (is_dir, is_file) = if kind.is_symlink() {
                let target = join(root, &rel);
                match std::fs::metadata(&target).at(&target) {
                    Ok(m) => (m.is_dir(), m.is_file()),
                    Err(e) => {
                        out.errors.push(e);
                        complete = false;
                        continue;
                    }
                }
            } else {
                (kind.is_dir(), kind.is_file())
            };
            if is_dir {
                if was_file {
                    files.insert(name.clone());
                }
                if !(is_maildir && name == b"tmp") {
                    subdirs.push(rel);
                }
            } else if is_file {
                out.files += 1;
                if was_dir {
                    gone.insert(rel);
                }
                if !was_file {
                    out.added.push(FilePath {
                        dir: path.clone(),
                        name,
                    });
                }
            }
        }
        stack.extend(subdirs.into_iter().rev().map(|p| (p, Some(here.clone()))));
        // After an error we cannot tell what is really missing (NEW-12).
        if complete {
            out.removed.extend(files.into_iter().map(|name| FilePath {
                dir: path.clone(),
                name,
            }));
            for dir in gone {
                files_below(c, &dir, &mut out.removed)?;
                out.gone_dirs.push(dir);
            }
            out.listed.push(state);
        }
    }
    Ok(out)
}

fn files_below(c: &Connection, dir: &[u8], out: &mut Vec<FilePath>) -> Result<()> {
    let from = [dir, b"/"].concat();
    let to = [dir, b"0"].concat(); // '0' follows '/'
    let mut q = c.prepare_cached(
        "SELECT dir.path, file.name FROM file JOIN dir ON dir.id = file.dir
         WHERE dir.path = ?1 OR (dir.path >= ?2 AND dir.path < ?3)",
    )?;
    for row in q.query_map((dir, from, to), |r| {
        Ok(FilePath {
            dir: r.get(0)?,
            name: r.get(1)?,
        })
    })? {
        out.push(row?);
    }
    Ok(())
}

//! Maildir flags and the tags that mirror them (§9).

use crate::error::{Error, Result, harmless};
use crate::store::{FilePath, MessageId, Tag, Tx, files_of};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

/// Flags whose tag means the same thing. `S` is the odd one: it means that
/// the tag `unread` is absent.
const TAGS: [(u8, &[u8]); 4] = [
    (b'D', b"draft"),
    (b'F', b"flagged"),
    (b'P', b"passed"),
    (b'R', b"replied"),
];
const UNREAD: &[u8] = b"unread";
const MARK: &[u8] = b":2,";

fn split(name: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = name.windows(MARK.len()).rposition(|w| w == MARK)?;
    Some((&name[..at], &name[at + MARK.len()..]))
}

/// `Some(true)` for `new`, `Some(false)` for `cur`, else not a maildir (MDS-1).
fn is_new(dir: &[u8]) -> Option<bool> {
    match dir.rsplit(|&b| b == b'/').next() {
        Some(b"new") => Some(true),
        Some(b"cur") => Some(false),
        _ => None,
    }
}

/// Updates tags from the flags of all of a message's files (MDS-2, MDS-3).
/// `keep` holds tags that must stay even if no file has their flag (MDS-4).
pub fn apply_flags(
    files: &[FilePath],
    fresh: bool,
    keep: &BTreeSet<Tag>,
    tags: &mut BTreeSet<Tag>,
) {
    let mut known = false;
    let mut flags: BTreeSet<u8> = BTreeSet::new();
    for file in files {
        match (is_new(&file.dir), split(&file.name)) {
            (Some(_), Some((_, f))) => {
                known = true;
                flags.extend(f);
            }
            (Some(true), None) => known |= fresh,
            // A name without flags says nothing about them.
            _ => {}
        }
    }
    if !known {
        return;
    }
    for (flag, tag) in TAGS {
        if flags.contains(&flag) {
            tags.insert(tag.to_owned());
        } else if !keep.contains(tag) {
            tags.remove(tag);
        }
    }
    if flags.contains(&b'S') {
        tags.remove(UNREAD);
    } else {
        tags.insert(UNREAD.to_owned());
    }
}

/// The path a file should have for these tags, or `None` to leave it alone.
pub(crate) fn wanted_path(file: &FilePath, tags: &BTreeSet<Tag>) -> Option<FilePath> {
    let new = is_new(&file.dir)?;
    let (base, old) = split(&file.name).unwrap_or((&file.name, b""));
    if !old.is_sorted_by(|a, b| a < b) {
        return None;
    }
    let mut flags: BTreeSet<u8> = old.iter().copied().collect();
    let mut set = |flag, on| {
        if on {
            flags.insert(flag)
        } else {
            flags.remove(&flag)
        }
    };
    for (flag, tag) in TAGS {
        set(flag, tags.contains(tag));
    }
    set(b'S', !tags.contains(UNREAD));
    if flags.iter().eq(old.iter()) {
        return None;
    }
    let dir = if new && !flags.is_empty() {
        [&file.dir[..file.dir.len() - 3], b"cur"].concat()
    } else {
        file.dir.clone()
    };
    let flags: Vec<u8> = flags.into_iter().collect();
    Some(FilePath {
        dir,
        name: [base, MARK, &flags].concat(),
    })
}

/// Renames without ever replacing another file (MDS-9).
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    match renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE) {
        // Not every file system can do this in one step.
        Err(rustix::io::Errno::INVAL | rustix::io::Errno::NOSYS) => {
            if to.symlink_metadata().is_ok() {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
            std::fs::rename(from, to)
        }
        r => r.map_err(Into::into),
    }
}

/// Renames a message's files to match its tags (MDS-5). A file that cannot be
/// renamed is reported and left; the tags still stand (MDS-11). If we stop
/// before the commit, the next `new` sees an ordinary rename (MDS-10).
pub fn sync_files(tx: &mut Tx, root: &Path, msg: MessageId, tags: &BTreeSet<Tag>) -> Result<()> {
    for file in files_of(tx, msg)? {
        let Some(want) = wanted_path(&file, tags) else {
            continue;
        };
        let (from, to) = (file.under(root), want.under(root));
        if tx.is_known(&want)? {
            // That file is gone or moved, and only `new` can tell which.
            eprintln!(
                "Warning: {}: not renamed, because the index has another message there. Run 'notmuchmore new'.",
                harmless(&from.display().to_string())
            );
            continue;
        }
        match rename_new(&from, &to) {
            Ok(()) => tx.rename_file(&file, &want)?,
            Err(e) => eprintln!("Warning: {}", Error::Io(from, e)),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str) -> FilePath {
        let (dir, name) = path.rsplit_once('/').unwrap();
        FilePath {
            dir: dir.into(),
            name: name.into(),
        }
    }
    fn set(tags: &str) -> BTreeSet<Tag> {
        tags.split_whitespace()
            .map(|t| t.as_bytes().to_owned())
            .collect()
    }
    fn flags(files: &[&str], fresh: bool, tags: &str) -> BTreeSet<Tag> {
        let files: Vec<_> = files.iter().map(|p| f(p)).collect();
        let mut t = set(tags);
        apply_flags(
            &files,
            fresh,
            &if fresh { set(tags) } else { set("") },
            &mut t,
        );
        t
    }

    #[test]
    fn files_to_tags() {
        assert_eq!(
            flags(&["i/cur/a:2,FRS"], false, "unread inbox"),
            set("inbox flagged replied")
        );
        assert_eq!(
            flags(&["i/cur/a:2,S", "i/cur/b:2,F"], false, ""),
            set("flagged")
        );
        assert_eq!(flags(&["i/cur/a:2,"], false, "flagged x"), set("unread x"));
        assert_eq!(
            flags(&["i/cur/a"], false, "flagged replied"),
            set("flagged replied")
        );
        assert_eq!(flags(&["i/other/a:2,S"], true, "unread"), set("unread"));
        assert_eq!(flags(&["i/new/a"], true, "inbox"), set("inbox unread"));
        assert_eq!(
            flags(&["i/cur/a:2,S"], true, "flagged unread"),
            set("flagged")
        );
    }

    #[test]
    fn tags_to_files() {
        let want = |path: &str, tags: &str| wanted_path(&f(path), &set(tags));
        assert_eq!(
            want("i/cur/b1:2,STa", "flagged"),
            Some(f("i/cur/b1:2,FSTa"))
        );
        assert_eq!(want("i/cur/a:2,S", "unread"), Some(f("i/cur/a:2,")));
        assert_eq!(want("i/new/a", ""), Some(f("i/cur/a:2,S")));
        assert_eq!(want("i/new/a", "unread"), None);
        assert_eq!(want("i/cur/a", "unread"), None);
        assert_eq!(want("i/cur/a:2,SR", "flagged"), None);
        assert_eq!(want("i/cur/a:2,SS", "flagged"), None);
        assert_eq!(want("i/mh/a", "flagged"), None);
        assert_eq!(
            wanted_path(
                &FilePath {
                    dir: b"new".into(),
                    name: b"a".into()
                },
                &set("")
            ),
            Some(f("cur/a:2,S"))
        );
    }

    #[test]
    fn never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let (a, b) = (d.path().join("a"), d.path().join("b"));
        std::fs::write(&a, "a").unwrap();
        std::fs::write(&b, "b").unwrap();
        assert!(rename_new(&a, &b).is_err());
        assert_eq!(std::fs::read(&b).unwrap(), b"b");
        rename_new(&a, &d.path().join("c")).unwrap();
        assert!(!a.exists());
    }
}

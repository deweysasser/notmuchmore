//! Tag changes and the line format shared by `tag --batch` and dumps (§11.7).

use crate::error::{Error, Result};
use crate::maildir;
use crate::query::{BLANK, Node};
use crate::store::{MessageId, Store, Tag, Tx, tags_of};
use crossbeam_channel::Receiver;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

const MAX_TAG: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub enum TagOp {
    Add(Tag),
    Remove(Tag),
}

impl TagOp {
    /// Reads `+tag` or `-tag`. `None` if it is neither.
    pub fn parse(arg: &[u8]) -> Result<Option<TagOp>> {
        let (op, tag): (fn(Tag) -> TagOp, _) = match arg {
            [b'+', tag @ ..] => (TagOp::Add, tag),
            [b'-', tag @ ..] => (TagOp::Remove, tag),
            _ => return Ok(None),
        };
        check(tag, arg[0] == b'+')?;
        Ok(Some(op(tag.to_owned())))
    }
}

fn check(tag: &[u8], add: bool) -> Result<()> {
    let problem = if tag.is_empty() {
        "empty tag forbidden"
    } else if add && tag[0] == b'-' {
        "tag starting with '-' forbidden"
    } else if tag.len() > MAX_TAG {
        "tag too long"
    } else {
        return Ok(());
    };
    Err(Error::msg(format!("Error: {problem}")))
}

/// Applies changes in order (TAG-1).
pub fn apply(ops: &[TagOp], tags: &mut BTreeSet<Tag>) {
    for op in ops {
        match op {
            TagOp::Add(t) => {
                tags.insert(t.clone());
            }
            TagOp::Remove(t) => {
                tags.remove(t);
            }
        }
    }
}

/// `%NN`-encodes a string (DMP-1).
pub fn encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || b"@=.,_+-".contains(&b) {
            out.push(char::from(b));
        } else {
            let _ = write!(out, "%{b:02x}");
        }
    }
    out
}

/// Reverses [`encode`]. `None` if a `%` is not followed by two hex digits.
pub fn decode(text: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(text.len());
    let mut rest = text;
    while let Some((&b, tail)) = rest.split_first() {
        if b != b'%' {
            out.push(b);
            rest = tail;
            continue;
        }
        let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
        if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        out.push(u8::from_str_radix(hex, 16).ok()?);
        rest = &tail[2..];
    }
    Some(out)
}

/// A line of `tag --batch` input or of a dump.
#[derive(Debug, PartialEq)]
pub struct Line<'a> {
    pub ops: Vec<TagOp>,
    pub query: &'a str,
}

/// Parses `+tag|-tag … [--] query`. `None` for blank lines and comments.
pub fn parse_line(line: &[u8]) -> Result<Option<Line<'_>>> {
    // Not every ASCII blank: an ID can end in a form feed (QRY-17).
    let end = line.iter().rposition(|b| !BLANK.contains(&char::from(*b)));
    let line = &line[..end.map_or(0, |n| n + 1)];
    if line.trim_ascii().is_empty() || line.trim_ascii_start().starts_with(b"#") {
        return Ok(None);
    }
    let shown = String::from_utf8_lossy(line);
    let mut rest = line.trim_ascii_start();
    let mut ops = Vec::new();
    while matches!(rest.first(), Some(b'+' | b'-')) {
        let n = rest
            .iter()
            .position(|b| matches!(b, b' ' | b'\t'))
            .unwrap_or(rest.len());
        let (word, tail) = rest.split_at(n);
        rest = tail.trim_ascii_start();
        if word == b"--" {
            break;
        }
        let arg = decode(word)
            .ok_or_else(|| Error::msg(format!("hex decoding of tag failed: {shown}")))?;
        ops.extend(TagOp::parse(&arg).map_err(|e| Error::msg(format!("{e}: {shown}")))?);
    }
    let query = std::str::from_utf8(rest)
        .map_err(|_| Error::msg(format!("query is not UTF-8: {shown}")))?;
    if query.is_empty() {
        return Err(Error::msg(format!("no query after tags: {shown}")));
    }
    Ok(Some(Line { ops, query }))
}

/// How to change one message's tags.
#[derive(Debug, Clone)]
pub struct Change {
    pub msg: MessageId,
    pub clear: bool,
    pub ops: Vec<TagOp>,
}

fn change_one(
    tx: &mut Tx,
    msg: MessageId,
    clear: bool,
    ops: &[TagOp],
    sync: Option<&Path>,
) -> Result<()> {
    let exists: bool = tx
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM message WHERE id = ? AND ghost = 0)")?
        .query_row([msg], |r| r.get(0))?;
    if !exists {
        return Ok(()); // Removed by someone else since the query ran.
    }
    let mut tags = tags_of(tx, msg)?;
    if clear {
        tags.clear();
    }
    apply(ops, &mut tags);
    if tx.set_tags(msg, &tags)?
        && let Some(root) = sync
    {
        maildir::sync_files(tx, root, msg, &tags)?;
    }
    Ok(())
}

/// Most time one transaction of a batch takes, so that little is lost if it
/// is killed.
const MAX_BATCH: Duration = Duration::from_secs(1);

/// Runs lines of `tag --batch`, many to a transaction, as each commit waits
/// for the disk. Each line sees the effect of those before it. `find` parses a
/// query. Never waits for input while holding the lock. Returns whether every
/// line was good.
pub fn batch(
    store: &mut Store,
    lines: &Receiver<io::Result<Vec<u8>>>,
    clear: bool,
    sync: Option<&Path>,
    find: impl Fn(&str) -> Result<Node>,
) -> Result<bool> {
    let mut good = true;
    let mut ops: Vec<TagOp> = Vec::new();
    // Messages that the current line still has to change.
    let mut todo: std::vec::IntoIter<MessageId> = Vec::new().into_iter();
    loop {
        let mut next = None;
        if todo.as_slice().is_empty() {
            match lines.recv() {
                Ok(line) => next = Some(line),
                Err(_) => return Ok(good),
            }
        }
        store.write(|tx| {
            let start = Instant::now();
            let due = |tx: &Tx| {
                let t = start.elapsed();
                t > MAX_BATCH || t > Duration::from_millis(20) && tx.wanted()
            };
            loop {
                for msg in todo.by_ref() {
                    change_one(tx, msg, clear, &ops, sync)?;
                    if due(tx) {
                        return Ok(());
                    }
                }
                let Some(line) = next.take().or_else(|| lines.try_recv().ok()) else {
                    return Ok(());
                };
                let line = line.map_err(|e| Error::Io("input".into(), e))?;
                let parsed = parse_line(&line).and_then(|l| match l {
                    Some(l) => Ok(Some((find(l.query)?, l.ops))),
                    None => Ok(None),
                });
                match parsed {
                    Ok(Some((node, o))) => {
                        ops = o;
                        todo = node.matches(tx)?.iter().collect::<Vec<_>>().into_iter();
                    }
                    Ok(None) => {}
                    Err(Error::Msg(m)) => {
                        eprintln!("Warning: {}", crate::search::sanitize(&m));
                        good = false;
                    }
                    Err(e) => return Err(e),
                }
                if due(tx) {
                    return Ok(());
                }
            }
        })?;
    }
}

/// Applies changes, each atomic for its message (TAG-4), renaming files under
/// `sync` to match. Gives way to other writers between messages.
pub fn change(store: &mut Store, changes: &[Change], sync: Option<&Path>) -> Result<()> {
    let mut rest = changes.iter().peekable();
    while rest.peek().is_some() {
        store.write(|tx| {
            let start = Instant::now();
            for c in rest.by_ref() {
                change_one(tx, c.msg, c.clear, &c.ops, sync)?;
                if start.elapsed() > Duration::from_millis(20) && tx.wanted() {
                    break;
                }
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_vectors() {
        for (raw, text) in [
            (&b"inbox"[..], "inbox"),
            (b"a b", "a%20b"),
            (b"from:bob", "from%3abob"),
            (b"%", "%25"),
            (b"\xff\n", "%ff%0a"),
            (b"A@=.,_+-", "A@=.,_+-"),
        ] {
            assert_eq!(encode(raw), text);
            assert_eq!(decode(text.as_bytes()).as_deref(), Some(raw));
        }
        for bad in ["%", "%2", "%zz", "%+1"] {
            assert_eq!(decode(bad.as_bytes()), None, "{bad}");
        }
        assert_eq!(decode(b"%C3").as_deref(), Some(&b"\xc3"[..]));
    }

    #[test]
    fn ops_in_order() {
        let ops: Vec<_> = ["+a", "+b", "-a"]
            .iter()
            .map(|a| TagOp::parse(a.as_bytes()).unwrap().unwrap())
            .collect();
        let mut tags = BTreeSet::new();
        apply(&ops, &mut tags);
        assert_eq!(tags, BTreeSet::from([b"b".to_vec()]));
        assert_eq!(TagOp::parse(b"word").unwrap(), None);
        assert_eq!(
            TagOp::parse(b"--x").unwrap(),
            Some(TagOp::Remove(b"-x".to_vec()))
        );
        for bad in ["+", "-", "+-x"] {
            assert!(TagOp::parse(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(TagOp::parse(format!("+{}", "x".repeat(201)).as_bytes()).is_err());
        assert!(TagOp::parse(format!("+{}", "x".repeat(200)).as_bytes()).is_ok());
    }

    #[test]
    fn lines() {
        let line = |s: &'static str| parse_line(s.as_bytes()).unwrap().unwrap();
        let l = line("+a%20b -c -- id:x@y");
        assert_eq!(
            l.ops,
            [TagOp::Add(b"a b".to_vec()), TagOp::Remove(b"c".to_vec())]
        );
        assert_eq!(l.query, "id:x@y");
        assert_eq!(line("+a id:x").query, "id:x");
        assert_eq!(line(" -- id:untagged").ops, []);
        assert_eq!(line("+a -- -tag:b").query, "-tag:b");
        assert_eq!(parse_line(b"# note").unwrap(), None);
        assert_eq!(parse_line(b"  \n").unwrap(), None);
        for bad in ["+a", "+a --", "+%zz id:x", "+ id:x", "--"] {
            assert!(parse_line(bad.as_bytes()).is_err(), "{bad}");
        }
    }
}

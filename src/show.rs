//! `show`: messages in their threads (§11.4).

use crate::emit::{self, Format, Value};
use crate::error::{Error, Result};
use crate::message;
use crate::query::lone_id_term;
use crate::reldate;
use crate::render::{Body, Mail, date_of, text_header};
use crate::search::{Search, Window};
use crate::store::{MessageId, files_of, tags_of};
use jiff::ZonedDateTime;
use rusqlite::Connection;
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Text,
    Structured(Format),
    Mbox,
    Raw,
}

#[derive(Debug, Clone)]
pub struct Options {
    pub style: Style,
    pub version: i64,
    /// Also show the other messages of each thread.
    pub entire_thread: bool,
    pub part: Option<usize>,
    /// Which file of the message to read, from 1.
    pub duplicate: Option<usize>,
    /// `None` leaves the body out.
    pub body: Option<Body>,
    pub extra_headers: Vec<String>,
    pub window: Window,
}

pub struct Shower<'a> {
    pub c: &'a Connection,
    pub root: &'a Path,
    pub options: &'a Options,
}

/// A message to show.
pub struct Item {
    id: MessageId,
    mid: String,
    timestamp: i64,
    matched: bool,
    excluded: bool,
}

struct Node {
    item: Item,
    children: Vec<usize>,
}

/// Messages of a thread, oldest first, and which of them start it.
struct Tree {
    nodes: Vec<Node>,
    top: Vec<usize>,
}

/// Cuts every cycle at its oldest message. Forged headers can make them.
fn cut_cycles(parents: &mut [Option<usize>]) {
    let mut seen = vec![usize::MAX; parents.len()];
    for start in 0..parents.len() {
        let mut at = Some(start);
        while let Some(i) = at.filter(|&i| seen[i] == usize::MAX) {
            seen[i] = start;
            at = parents[i];
        }
        if let Some(i) = at.filter(|&i| seen[i] == start) {
            let mut oldest = i;
            let mut next = parents[i];
            while let Some(n) = next.filter(|&n| n != i) {
                oldest = oldest.min(n);
                next = parents[n];
            }
            parents[oldest] = None;
        }
    }
}

/// Goes through a tree without recursion, as threads can be very deep. `f`
/// gets a node, or `None` where the children of a node end.
fn walk(tree: &Tree, mut f: impl FnMut(Option<&Item>) -> Result<()>) -> Result<()> {
    let mut stack: Vec<Option<usize>> = tree.top.iter().rev().map(|&i| Some(i)).collect();
    while let Some(step) = stack.pop() {
        let node = step.map(|i| &tree.nodes[i]);
        f(node.map(|n| &n.item))?;
        if let Some(n) = node {
            stack.push(None);
            stack.extend(n.children.iter().rev().map(|&i| Some(i)));
        }
    }
    Ok(())
}

impl Item {
    pub fn new(id: MessageId, mid: String) -> Self {
        Item {
            id,
            mid,
            timestamp: 0,
            matched: false,
            excluded: false,
        }
    }

    pub fn mid(&self) -> &str {
        &self.mid
    }

    #[must_use]
    pub fn unmatched(self) -> Self {
        Item {
            matched: false,
            ..self
        }
    }
}

impl Shower<'_> {
    /// The mail of a message, from the file that the options ask for.
    pub fn open(&self, item: &Item) -> Result<Mail> {
        Ok(self.mail(item, &self.files(item.id)?)?.1)
    }

    fn tree(&self, search: &Search, thread: i64) -> Result<Tree> {
        let mut q = self.c.prepare_cached(
            "SELECT id, mid, ts, parent FROM message WHERE thread = ? AND ghost = 0 ORDER BY ts, id",
        )?;
        let mut nodes = Vec::new();
        let mut parent_ids: Vec<Option<MessageId>> = Vec::new();
        let mut rows = q.query([thread])?;
        while let Some(r) = rows.next()? {
            let id = r.get(0)?;
            nodes.push(Node {
                item: Item {
                    id,
                    mid: r.get(1)?,
                    timestamp: r.get(2)?,
                    matched: search.is_match(id),
                    excluded: search.is_excluded(id),
                },
                children: Vec::new(),
            });
            parent_ids.push(r.get(3)?);
        }
        let places: HashMap<MessageId, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.item.id, i))
            .collect();
        let mut refs = self
            .c
            .prepare_cached("SELECT target FROM ref WHERE msg = ? ORDER BY ord DESC")?;
        let mut parents = Vec::with_capacity(nodes.len());
        for (i, parent) in parent_ids.into_iter().enumerate() {
            let mut found = parent.and_then(|p| places.get(&p).copied());
            if found.is_none() && parent.is_some() {
                // We do not have the parent. Its closest ancestor will do.
                let mut rows = refs.query([nodes[i].item.id])?;
                while let (None, Some(r)) = (found, rows.next()?) {
                    found = places.get(&r.get(0)?).copied();
                }
            }
            parents.push(found.filter(|&p| p != i));
        }
        cut_cycles(&mut parents);
        let mut top = Vec::new();
        for (i, parent) in parents.into_iter().enumerate() {
            match parent {
                Some(p) => nodes[p].children.push(i),
                None => top.push(i),
            }
        }
        Ok(Tree { nodes, top })
    }

    fn files(&self, id: MessageId) -> Result<Vec<PathBuf>> {
        let files = files_of(self.c, id)?;
        Ok(files.iter().map(|f| f.under(self.root)).collect())
    }

    /// Reads the wanted file of a message, or else the first that can be read.
    fn mail(&self, item: &Item, files: &[PathBuf]) -> Result<(usize, Mail)> {
        if let Some(n) = self.options.duplicate {
            let path = n.checked_sub(1).and_then(|n| files.get(n)).ok_or_else(|| {
                Error::msg(format!(
                    "Error: {} has only {} files.",
                    lone_id_term(&item.mid),
                    files.len()
                ))
            })?;
            return Ok((n, Mail::open(path)?));
        }
        let mut problem = Error::msg(format!("Error: {} has no file.", lone_id_term(&item.mid)));
        for (i, path) in files.iter().enumerate() {
            match Mail::open(path) {
                Ok(mail) => return Ok((i + 1, mail)),
                Err(e) => problem = e,
            }
        }
        Err(problem)
    }

    fn tags(&self, item: &Item) -> Result<Vec<String>> {
        let tags = tags_of(self.c, item.id)?;
        Ok(tags
            .iter()
            .map(|t| String::from_utf8_lossy(t).into_owned())
            .collect())
    }

    /// A message as structured data.
    pub fn value(&self, item: &Item) -> Result<Value> {
        let files = self.files(item.id)?;
        let (nth, mail) = self.mail(item, &files)?;
        let name = |p: &PathBuf| Value::Str(p.to_string_lossy().into_owned());
        let filename = match self.options.version {
            ..3 => files.first().map_or(Value::Null, name),
            _ => Value::List(files.iter().map(name).collect()),
        };
        let tags = self.tags(item)?.into_iter().map(Value::Str).collect();
        let mut out = vec![
            ("id".into(), item.mid.as_str().into()),
            ("match".into(), item.matched.into()),
            ("excluded".into(), item.excluded.into()),
            ("filename".into(), filename),
            ("timestamp".into(), Value::Int(item.timestamp)),
            (
                "date_relative".into(),
                Value::Str(reldate::format(item.timestamp, &ZonedDateTime::now())),
            ),
            ("tags".into(), Value::List(tags)),
            ("duplicate".into(), Value::Int(nth as i64)),
        ];
        if let Some(body) = self.options.body {
            out.push(("body".into(), mail.body_value(body)));
        }
        if self.options.version >= 4 {
            out.push(("crypto".into(), Value::Map(Vec::new())));
        }
        let headers = mail.headers_value(&self.options.extra_headers);
        out.push(("headers".into(), headers));
        Ok(Value::Map(out))
    }

    fn text(&self, item: &Item, depth: usize, out: &mut dyn Write) -> Result<()> {
        let files = self.files(item.id)?;
        let (nth, mail) = self.mail(item, &files)?;
        let line = |s: &str| s.replace(|c: char| c.is_control(), " ");
        writeln!(
            out,
            "\x0cmessage{{ {} depth:{depth} match:{} excluded:{} filename:{}",
            lone_id_term(&item.mid),
            u8::from(item.matched),
            u8::from(item.excluded),
            line(&files[nth - 1].to_string_lossy())
        )?;
        writeln!(
            out,
            "\x0cheader{{\n{} ({}) ({})",
            line(&text_header(&mail.fields(), "From")),
            reldate::format(item.timestamp, &ZonedDateTime::now()),
            line(&self.tags(item)?.join(" "))
        )?;
        mail.headers_text(out)?;
        writeln!(out, "\x0cheader}}")?;
        if let Some(body) = self.options.body {
            mail.body_text(body, out)?;
        }
        writeln!(out, "\x0cmessage}}")?;
        Ok(())
    }

    /// Writes a message the way mbox files hold it (SHW-6).
    fn mbox(&self, item: &Item, out: &mut dyn Write) -> Result<()> {
        let (_, mail) = self.mail(item, &self.files(item.id)?)?;
        let fields = mail.fields();
        let sender = message::people(message::address_header(&fields, "From"))
            .into_iter()
            .map(|m| m.address)
            .find(|a| !a.is_empty() && !a.contains(|c: char| c.is_whitespace() || c.is_control()));
        let date = date_of(&fields).with_time_zone(jiff::tz::TimeZone::UTC);
        writeln!(
            out,
            "From {} {}",
            sender.as_deref().unwrap_or("MAILER-DAEMON"),
            date.strftime("%a %b %e %H:%M:%S %Y")
        )?;
        for line in mail.raw().split_inclusive(|&b| b == b'\n') {
            let after = line.iter().position(|&b| b != b'>').unwrap_or(0);
            if line[after..].starts_with(b"From ") {
                out.write_all(b">")?;
            }
            out.write_all(line)?;
        }
        if !mail.raw().ends_with(b"\n") {
            writeln!(out)?;
        }
        writeln!(out)?;
        Ok(())
    }

    /// The only match of a query.
    pub fn single(&self, search: &Search) -> Result<Item> {
        let n = search.count_messages();
        let mut found = None;
        if n == 1 {
            search.messages(Window::default(), |id, mid| {
                found = Some((id, mid));
                Ok(())
            })?;
        }
        let (id, mid) = found.ok_or_else(|| {
            Error::msg(format!(
                "Error: search term did not match precisely one message (matched {n} messages)."
            ))
        })?;
        Ok(Item {
            id,
            mid,
            timestamp: self
                .c
                .query_row("SELECT ts FROM message WHERE id = ?", [id], |r| r.get(0))?,
            matched: true,
            excluded: search.is_excluded(id),
        })
    }

    /// Shows one message, or a part of it, by itself.
    pub fn show_single(&self, search: &Search, out: &mut dyn Write) -> Result<()> {
        let item = self.single(search)?;
        let part = self.options.part.unwrap_or(0);
        if part == 0 {
            match self.options.style {
                Style::Structured(f) => {
                    emit::write(&self.value(&item)?, f, out)?;
                    writeln!(out)?;
                }
                Style::Text => self.text(&item, 0, out)?,
                Style::Mbox => self.mbox(&item, out)?,
                Style::Raw => {
                    let (_, mail) = self.mail(&item, &self.files(item.id)?)?;
                    out.write_all(mail.file())?;
                }
            }
            return Ok(());
        }
        let (_, mail) = self.mail(&item, &self.files(item.id)?)?;
        let body = self.options.body.unwrap_or(Body { html: false });
        let shown = match self.options.style {
            Style::Structured(f) => match mail.part_value(part, body) {
                Some(v) => {
                    emit::write(&v, f, out)?;
                    writeln!(out)?;
                    true
                }
                None => false,
            },
            Style::Text => mail.part_text(part, body, out)?,
            Style::Raw | Style::Mbox => match mail.part_raw(part) {
                Some(bytes) => {
                    out.write_all(&bytes)?;
                    true
                }
                None => false,
            },
        };
        if !shown {
            return Err(Error::msg(format!(
                "Error: {} has no part {part}.",
                lone_id_term(&item.mid)
            )));
        }
        Ok(())
    }

    /// Shows every match in its thread. Returns whether all could be read.
    pub fn show_threads(&self, search: &Search, out: &mut dyn Write) -> Result<bool> {
        let mut good = true;
        let mut check = |r: Result<()>| match r {
            // Without somewhere to write there is no point in going on.
            Err(e @ Error::Io(..)) if e.is_output() => Err(e),
            Err(e) => {
                eprintln!("{e}");
                good = false;
                Ok(())
            }
            Ok(()) => Ok(()),
        };
        let format = match self.options.style {
            Style::Structured(f) => Some(f),
            _ => None,
        };
        let (open, comma, close): (&[u8], &[u8], &[u8]) = match format {
            Some(Format::Json) => (b"[", b", ", b"]"),
            _ => (b"(", b" ", b")"),
        };
        if format.is_some() {
            out.write_all(open)?;
        }
        let mut first_thread = true;
        search.threads(self.options.window, |thread| {
            let tree = self.tree(search, thread)?;
            let mut first = true;
            // Whether each message around this one is shown.
            let mut shown: Vec<bool> = Vec::new();
            if format.is_some() {
                if !first_thread {
                    out.write_all(comma)?;
                }
                out.write_all(open)?;
            }
            first_thread = false;
            walk(&tree, |item| {
                let Some(item) = item else {
                    shown.pop();
                    first = false;
                    if format.is_some() {
                        out.write_all(close)?;
                        out.write_all(close)?;
                    }
                    return Ok(());
                };
                let wanted = item.matched || self.options.entire_thread;
                let depth = shown.iter().filter(|s| **s).count();
                shown.push(wanted);
                match self.options.style {
                    Style::Structured(f) => {
                        if !first {
                            out.write_all(comma)?;
                        }
                        out.write_all(open)?;
                        let value = match wanted.then(|| self.value(item)) {
                            Some(Ok(v)) => v,
                            Some(Err(e)) => {
                                check(Err(e))?;
                                Value::Null
                            }
                            None => Value::Null,
                        };
                        emit::write(&value, f, out)?;
                        out.write_all(comma)?;
                        out.write_all(open)?;
                    }
                    Style::Mbox if wanted => check(self.mbox(item, out))?,
                    Style::Text if wanted => check(self.text(item, depth, out))?,
                    _ => {}
                }
                first = true;
                Ok(())
            })?;
            if format.is_some() {
                out.write_all(close)?;
            }
            Ok(())
        })?;
        if format.is_some() {
            out.write_all(close)?;
            writeln!(out)?;
        }
        Ok(good)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cycles_are_cut_at_the_oldest() {
        let cut = |parents: &[Option<usize>]| {
            let mut p = parents.to_vec();
            cut_cycles(&mut p);
            p
        };
        assert_eq!(cut(&[None, Some(0), Some(1)]), [None, Some(0), Some(1)]);
        assert_eq!(cut(&[Some(1), Some(0)]), [None, Some(0)]);
        assert_eq!(
            cut(&[Some(1), Some(3), Some(1), Some(2)]),
            [Some(1), None, Some(1), Some(2)]
        );
        assert_eq!(cut(&[Some(0), Some(0)]), [None, Some(0)]);
    }
}

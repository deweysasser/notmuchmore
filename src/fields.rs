//! Tests on stored values, for query terms that no index answers: regular
//! expressions, prefixes, "any value", and "the same value as".

use crate::error::{Error, Result};
use crate::query::{Field, Node, Text};
use crate::set::Set;
use crate::store::thread_name;
use crate::text;
use regex::bytes::{Regex, RegexBuilder};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};

/// A field whose values are stored whole.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Tag,
    Id,
    From,
    Subject,
    Path,
    Folder,
    Property,
    Thread,
}

#[derive(Debug, Clone)]
pub struct Pattern(Regex);

impl PartialEq for Pattern {
    fn eq(&self, other: &Self) -> bool {
        self.0.as_str() == other.0.as_str()
    }
}

impl Pattern {
    /// Compiles a pattern. Matching takes linear time (QRY-14).
    pub fn new(text: &str) -> Result<Self> {
        RegexBuilder::new(text)
            .dot_matches_new_line(true)
            .build()
            .map(Pattern)
            .map_err(|e| Error::msg(format!("Error: bad regular expression '{text}': {e}")))
    }
    pub fn text(&self) -> &str {
        self.0.as_str()
    }
}

/// What a stored value must be like.
#[derive(Debug, Clone, PartialEq)]
pub enum Test {
    Regex(Pattern),
    Starts(String),
    Any,
}

impl Test {
    pub fn accepts(&self, value: &[u8]) -> bool {
        match self {
            Test::Regex(p) => p.0.is_match(value),
            Test::Starts(s) => value.starts_with(s.as_bytes()),
            Test::Any => !value.is_empty(),
        }
    }
}

fn bytes(v: ValueRef<'_>) -> &[u8] {
    match v {
        ValueRef::Text(b) | ValueRef::Blob(b) => b,
        _ => b"",
    }
}

/// Messages with a value for which `test` holds.
pub fn matching(c: &Connection, key: Key, test: &Test) -> Result<Set> {
    // Each distinct value is tested once, and stands for rows of `of`.
    let (values, of) = match key {
        Key::Tag => (
            "SELECT id, name FROM tagname",
            Some("SELECT id_set(msg) FROM tag WHERE tag = ?"),
        ),
        Key::Path => (
            "SELECT id, path FROM dir",
            Some("SELECT id_set(msg) FROM file WHERE dir = ?"),
        ),
        Key::Folder => (
            "SELECT id, folder FROM dir",
            Some("SELECT id_set(msg) FROM file WHERE dir = ?"),
        ),
        Key::Id => ("SELECT id, mid FROM message WHERE ghost = 0", None),
        Key::From => ("SELECT id, sender FROM message WHERE ghost = 0", None),
        Key::Subject => ("SELECT id, subject FROM message WHERE ghost = 0", None),
        Key::Property => ("SELECT msg, key || '=' || value FROM property", None),
        Key::Thread => (
            "SELECT id, printf('%016x', thread) FROM message WHERE ghost = 0",
            None,
        ),
    };
    let mut out = Set::default();
    let mut q = c.prepare_cached(values)?;
    let mut rows = q.query([])?;
    while let Some(row) = rows.next()? {
        if !test.accepts(bytes(row.get_ref(1)?)) {
            continue;
        }
        let id: i64 = row.get(0)?;
        match of {
            None => out.insert(id),
            Some(of) => out.or(&c.prepare_cached(of)?.query_row([id], |r| r.get(0))?),
        }
    }
    Ok(out)
}

/// What messages are compared by in `(… (matching …))`.
#[derive(Debug, Clone, PartialEq)]
pub enum By {
    Key(Key),
    /// Any word of the field in common.
    Words(Field),
}

/// Messages that share a value with one of `with`.
pub fn sharing(c: &Connection, by: &By, with: &Set) -> Result<Set> {
    let set = |sql: &str, p: &dyn rusqlite::ToSql| -> Result<Set> {
        Ok(c.prepare_cached(sql)?.query_row([p], |r| r.get(0))?)
    };
    let mut out = Set::default();
    let ids = |sql: &str| -> Result<BTreeSet<i64>> {
        let mut q = c.prepare_cached(sql)?;
        let mut found = BTreeSet::new();
        for msg in with.iter() {
            for id in q.query_map([msg], |r| r.get(0))? {
                found.insert(id?);
            }
        }
        Ok(found)
    };
    let field = match by {
        By::Key(Key::Id) => return Ok(with.clone()),
        By::Key(Key::Tag) => {
            for tag in ids("SELECT tag FROM tag WHERE msg = ?")? {
                out.or(&set("SELECT id_set(msg) FROM tag WHERE tag = ?", &tag)?);
            }
            return Ok(out);
        }
        By::Key(Key::Thread) => {
            for t in ids("SELECT thread FROM message WHERE id = ?")? {
                out.or(&set(
                    "SELECT id_set(id) FROM message WHERE thread = ? AND ghost = 0",
                    &t,
                )?);
            }
            return Ok(out);
        }
        By::Key(key @ (Key::Path | Key::Folder)) => {
            let same = if *key == Key::Path {
                "SELECT id_set(msg) FROM file WHERE dir = ?"
            } else {
                "SELECT id_set(msg) FROM file WHERE dir IN (
                     SELECT id FROM dir WHERE folder = (SELECT folder FROM dir WHERE id = ?))"
            };
            for dir in ids("SELECT dir FROM file WHERE msg = ?")? {
                out.or(&set(same, &dir)?);
            }
            return Ok(out);
        }
        By::Key(Key::Property) => {
            let mut q = c.prepare_cached(
                "SELECT DISTINCT b.msg FROM property a JOIN property b USING(key, value) WHERE a.msg = ?",
            )?;
            for msg in with.iter() {
                for id in q.query_map([msg], |r| r.get(0))? {
                    out.insert(id?);
                }
            }
            return Ok(out);
        }
        By::Key(Key::From) => Field::Column("c_from"),
        By::Key(Key::Subject) => Field::Column("c_subject"),
        By::Words(f) => f.clone(),
    };
    let mut words: BTreeSet<String> = BTreeSet::new();
    match &field {
        Field::Column(name @ ("c_from" | "c_subject")) => {
            let sql = if *name == "c_from" {
                "SELECT sender FROM message WHERE id = ?"
            } else {
                "SELECT subject FROM message WHERE id = ?"
            };
            let mut q = c.prepare_cached(sql)?;
            for msg in with.iter() {
                let value: Option<String> = q.query_row([msg], |r| r.get(0)).optional()?;
                let found = text::words(&value.unwrap_or_default()).unwrap_or_default();
                words.extend(found.into_iter().map(|w| w.text));
            }
        }
        // The index does not store words by message, so look at all of them.
        Field::Column(_) | Field::Any | Field::Header(_) => {
            let (column, start) = match &field {
                Field::Column(c) => (Some(*c), String::new()),
                Field::Header(h) => (Some("c_header"), format!("{h}:")),
                Field::Any => (None, String::new()),
            };
            each_place(c, None, |term, doc, col, _| {
                if column.is_none_or(|c| c == col)
                    && let Some(word) = term.strip_prefix(start.as_str())
                    // Neither stems nor the marks between fields.
                    && word.starts_with(|c| text::is_word_char(c) && c != 'Z')
                    && with.contains(doc)
                {
                    words.insert(word.to_owned());
                }
            })?;
        }
    }
    for w in words {
        let word = Text {
            field: field.clone(),
            words: vec![w],
            stem: false,
            prefix: false,
        };
        out.or(&Node::Text(word).matches(c)?);
    }
    Ok(out)
}

/// Calls `f(term, message, column, position)` for each word in the index, or
/// only for one term.
fn each_place(
    c: &Connection,
    term: Option<&str>,
    mut f: impl FnMut(&str, i64, &str, i64),
) -> Result<()> {
    c.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS temp.place USING fts5vocab(main, fts, instance)",
    )?;
    let sql = match term {
        Some(_) => "SELECT term, doc, col, offset FROM temp.place WHERE term = ?",
        None => "SELECT term, doc, col, offset FROM temp.place WHERE ? IS NULL",
    };
    let mut q = c.prepare_cached(sql)?;
    let mut rows = q.query([term])?;
    while let Some(r) = rows.next()? {
        let text = |i: usize| -> Result<&str> {
            Ok(std::str::from_utf8(bytes(r.get_ref(i)?)).unwrap_or_default())
        };
        f(text(0)?, r.get(1)?, text(2)?, r.get(3)?);
    }
    Ok(())
}

/// Whether one position can be picked from each sorted list so that they
/// increase, with the last at most `span` after the first.
fn in_order(lists: &[Vec<i64>], span: i64) -> bool {
    lists[0].iter().any(|&first| {
        let mut at = first;
        lists[1..].iter().all(|l| {
            // Taking the nearest one leaves most room for the rest.
            match l.get(l.partition_point(|p| *p <= at)) {
                Some(&p) => {
                    at = p;
                    p - first <= span
                }
                None => false,
            }
        })
    })
}

/// Keeps the messages in which `terms` come in this order, with the last at
/// most `span` positions after the first.
pub fn keep_ordered(
    c: &Connection,
    set: &mut Set,
    column: Option<&str>,
    terms: &[String],
    span: i64,
) -> Result<()> {
    let mut places: BTreeMap<(i64, String), Vec<Vec<i64>>> = BTreeMap::new();
    for (i, term) in terms.iter().enumerate() {
        each_place(c, Some(term), |_, doc, col, at| {
            if set.contains(doc) && column.is_none_or(|c| c == col) {
                places
                    .entry((doc, col.to_owned()))
                    .or_insert_with(|| vec![Vec::new(); terms.len()])[i]
                    .push(at);
            }
        })?;
    }
    let mut good = Set::default();
    for ((doc, _), mut lists) in places {
        for l in &mut lists {
            l.sort_unstable();
        }
        if in_order(&lists, span) {
            good.insert(doc);
        }
    }
    set.and(&good);
    Ok(())
}

/// Messages with any word in a field.
pub fn with_words(c: &Connection, field: &Field) -> Result<Set> {
    let column = match field {
        Field::Any => return Node::All.matches(c),
        Field::Header(h) => {
            let start = format!("c_header : \"{h}:\" *");
            return Ok(c
                .prepare_cached("SELECT id_set(rowid) FROM fts WHERE fts MATCH ?")?
                .query_row([start], |r| r.get(0))?);
        }
        Field::Column(name) => crate::message::COLUMNS
            .iter()
            .position(|c| Some(*c) == name.strip_prefix("c_"))
            .unwrap_or(usize::MAX),
    };
    // FTS5 keeps the number of words in each column, as varints.
    let mut out = Set::default();
    let mut q = c.prepare_cached("SELECT id, sz FROM fts_docsize")?;
    let mut rows = q.query([])?;
    while let Some(r) = rows.next()? {
        let sizes = bytes(r.get_ref(1)?);
        let size = sizes
            .split_inclusive(|b| b & 0x80 == 0)
            .nth(column)
            .unwrap_or_default();
        if size.iter().any(|b| b & 0x7f != 0) {
            out.insert(r.get(0)?);
        }
    }
    Ok(out)
}

/// The thread's name as queries write it.
pub fn thread_id(name: &str) -> Option<i64> {
    let id = i64::from_str_radix(name, 16).ok()?;
    (thread_name(id) == name).then_some(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::tests::assert_linear;

    #[test]
    fn positions_in_order() {
        let fits = |a: &[i64], b: &[i64], c: &[i64], span| {
            in_order(&[a.to_vec(), b.to_vec(), c.to_vec()], span)
        };
        assert!(fits(&[1, 10], &[2, 12], &[3, 13], 2));
        assert!(!fits(&[1, 10], &[2, 12], &[4, 13], 2));
        assert!(fits(&[1, 10], &[2, 12], &[4, 13], 3));
        assert!(!fits(&[5], &[5], &[6], 9));
        assert!(!fits(&[5], &[6], &[], 9));
    }

    /// Anyone can send a message that repeats a word a million times.
    #[test]
    fn repeated_words_take_linear_time() {
        assert_linear("ADJ", 5_000, |n| {
            let n = n as i64;
            assert!(!in_order(
                &[
                    (0..n).collect(),
                    (n + 9..2 * n + 9).map(|p| p * 2).collect()
                ],
                5
            ));
            assert!(!in_order(&[(n..2 * n).collect(), (0..n).collect()], 5));
        });
    }
}

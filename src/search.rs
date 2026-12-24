//! Running queries: counts, thread summaries and lists (§8.6, §11.3, §11.5).

use crate::emit::Value;
use crate::error::Result;
use crate::query::{Node, Plan, id_term};
use crate::reldate;
use crate::store::{FilePath, MessageId, Tag, files_of, tags_of};
use chrono::Local;
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params_from_iter};
use std::collections::{BTreeSet, HashSet};

/// What to do with messages that have an excluded tag (§8.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclude {
    True,
    False,
    All,
    Flag,
}

/// A query ready to run.
pub struct Search<'a> {
    c: &'a Connection,
    node: Node,
    exclude: Exclude,
    /// Tags that exclude a message from this query.
    excluded: Vec<Tag>,
    pub oldest_first: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Window {
    /// Negative counts from the end (SRC-10).
    pub offset: i64,
    pub limit: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Summary {
    pub thread: i64,
    pub timestamp: i64,
    pub matched: usize,
    pub total: usize,
    pub files: usize,
    pub authors: String,
    pub subject: String,
    pub matched_ids: Vec<String>,
    pub other_ids: Vec<String>,
    pub tags: Vec<String>,
}

struct Row {
    id: MessageId,
    mid: String,
    timestamp: i64,
    author: String,
    subject: String,
    files: usize,
    matched: bool,
    excluded: bool,
}

/// Replaces characters that could disturb a terminal (IDX-7).
pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\t' | '\n' => ' ',
            c if c.is_control() => '?',
            c => c,
        })
        .collect()
}

pub fn thread_name(id: i64) -> String {
    format!("{id:016x}")
}

impl<'a> Search<'a> {
    pub fn new(c: &'a Connection, node: Node, exclude: Exclude, exclude_tags: &[String]) -> Self {
        let mut mentioned = Vec::new();
        node.mentioned_tags(&mut mentioned);
        let excluded = match exclude {
            Exclude::False => Vec::new(),
            _ => exclude_tags
                .iter()
                .filter(|t| !mentioned.contains(&t.as_str()))
                .map(|t| t.clone().into_bytes())
                .collect(),
        };
        Search {
            c,
            node,
            exclude,
            excluded,
            oldest_first: false,
        }
    }

    /// Condition for "has an excluded tag".
    fn excluded_sql(&self, sql: &mut String, params: &mut Vec<Sql>) {
        if self.excluded.is_empty() {
            sql.push('0');
            return;
        }
        sql.push_str("EXISTS(SELECT 1 FROM tag JOIN tagname ON tagname.id = tag.tag WHERE tag.msg = m.id AND name IN (");
        sql.push_str(&vec!["?"; self.excluded.len()].join(", "));
        sql.push_str("))");
        params.extend(self.excluded.iter().map(|t| Sql::Blob(t.clone())));
    }

    /// `WHERE` for messages in the result.
    fn condition(&self, plan: Plan) -> (String, Vec<Sql>) {
        let (mut sql, mut params) = (String::from("m.ghost = 0 AND "), Vec::new());
        self.node.sql(plan, &mut sql, &mut params);
        if !self.excluded.is_empty() && self.exclude != Exclude::Flag {
            sql.push_str(" AND NOT ");
            self.excluded_sql(&mut sql, &mut params);
        }
        (sql, params)
    }

    fn number(&self, what: &str) -> Result<i64> {
        let (cond, params) = self.condition(Plan::Sets);
        let sql = format!("SELECT {what} WHERE {cond}");
        Ok(self
            .c
            .query_row(&sql, params_from_iter(params), |r| r.get(0))?)
    }

    pub fn count_messages(&self) -> Result<i64> {
        self.number("count(*) FROM message m")
    }
    pub fn count_threads(&self) -> Result<i64> {
        self.number("count(DISTINCT m.thread) FROM message m")
    }
    pub fn count_files(&self) -> Result<i64> {
        self.number("count(*) FROM file JOIN message m ON m.id = file.msg")
    }

    /// Calls `f` for each match in order, until it returns false.
    fn each(&self, plan: Plan, mut f: impl FnMut(MessageId, i64) -> Result<bool>) -> Result<()> {
        let (cond, params) = self.condition(plan);
        let dir = if self.oldest_first { "ASC" } else { "DESC" };
        // Testing one by one only pays off if reading in date order is free.
        let from = match plan {
            Plan::Probe => "message m INDEXED BY message_ts",
            Plan::Sets => "message m",
        };
        let sql = format!(
            "SELECT m.id, m.thread FROM {from} WHERE {cond} ORDER BY m.ts {dir}, m.id {dir}"
        );
        let mut q = self.c.prepare(&sql)?;
        let mut rows = q.query(params_from_iter(params))?;
        while let Some(r) = rows.next()? {
            if !f(r.get(0)?, r.get(1)?)? {
                break;
            }
        }
        Ok(())
    }

    /// All matching messages, in order.
    pub fn message_ids(&self) -> Result<Vec<MessageId>> {
        let mut out = Vec::new();
        self.each(Plan::Sets, |id, _| {
            out.push(id);
            Ok(true)
        })?;
        Ok(out)
    }

    /// Calls `f` for each matching message within the window.
    pub fn messages(
        &self,
        window: Window,
        mut f: impl FnMut(MessageId, String) -> Result<()>,
    ) -> Result<()> {
        let total = if window.offset < 0 {
            self.count_messages()?
        } else {
            0
        };
        let mut window = Slice::new(window, total);
        let plan = self.node.plan(self.c)?;
        self.each(plan, |id, _| {
            if window.take() {
                let mid = self
                    .c
                    .prepare_cached("SELECT mid FROM message WHERE id = ?")?
                    .query_row([id], |r| r.get(0))?;
                f(id, mid)?;
            }
            Ok(!window.done())
        })
    }

    /// Calls `f` for each matching thread within the window, with the IDs of
    /// all matches if they had to be collected.
    fn each_thread(
        &self,
        window: Window,
        mut f: impl FnMut(i64, Option<&HashSet<MessageId>>) -> Result<()>,
    ) -> Result<()> {
        let total = if window.offset < 0 {
            self.count_threads()?
        } else {
            0
        };
        let mut window = Slice::new(window, total);
        let mut seen = HashSet::new();
        if self.node.plan(self.c)? == Plan::Probe {
            return self.each(Plan::Probe, |_, thread| {
                if seen.insert(thread) && window.take() {
                    f(thread, None)?;
                }
                Ok(!window.done())
            });
        }
        let mut matches = Vec::new();
        self.each(Plan::Sets, |id, thread| {
            matches.push((id, thread));
            Ok(true)
        })?;
        let ids: HashSet<MessageId> = matches.iter().map(|m| m.0).collect();
        for (_, thread) in matches {
            if window.done() {
                break;
            }
            if seen.insert(thread) && window.take() {
                f(thread, Some(&ids))?;
            }
        }
        Ok(())
    }

    pub fn threads(&self, window: Window, mut f: impl FnMut(i64) -> Result<()>) -> Result<()> {
        self.each_thread(window, |t, _| f(t))
    }

    /// Calls `f` with a summary of each matching thread, as it is found.
    pub fn summaries(
        &self,
        window: Window,
        separators: (&str, &str),
        mut f: impl FnMut(Summary) -> Result<()>,
    ) -> Result<()> {
        self.each_thread(window, |thread, ids| {
            let rows = self.thread_rows(thread, ids)?;
            f(self.summarize(thread, &rows, separators)?)
        })
    }

    /// The messages of a thread, oldest first.
    fn thread_rows(&self, thread: i64, ids: Option<&HashSet<MessageId>>) -> Result<Vec<Row>> {
        let mut params = Vec::new();
        let mut matched = String::new();
        match ids {
            None => self.node.sql(Plan::Probe, &mut matched, &mut params),
            Some(_) => matched.push('0'),
        }
        let mut excluded = String::new();
        self.excluded_sql(&mut excluded, &mut params);
        params.push(Sql::Integer(thread));
        let sql = format!(
            "SELECT id, mid, ts, author, subject, (SELECT count(*) FROM file WHERE file.msg = m.id), {matched}, {excluded}
             FROM message m WHERE thread = ? AND ghost = 0 ORDER BY ts, id"
        );
        let mut q = self.c.prepare_cached(&sql)?;
        let rows = q.query_map(params_from_iter(params), |r| {
            let id = r.get(0)?;
            Ok(Row {
                id,
                mid: r.get(1)?,
                timestamp: r.get(2)?,
                author: r.get(3)?,
                subject: r.get(4)?,
                files: r.get::<_, u32>(5)? as usize,
                matched: match ids {
                    None => r.get(6)?,
                    Some(set) => set.contains(&id),
                },
                excluded: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let mut row = row?;
            if row.excluded && self.exclude == Exclude::All {
                continue;
            }
            row.matched &= !row.excluded;
            out.push(row);
        }
        Ok(out)
    }

    fn summarize(
        &self,
        thread: i64,
        rows: &[Row],
        (between, after_matched): (&str, &str),
    ) -> Result<Summary> {
        let mut tags = BTreeSet::new();
        let (mut matched, mut other): (Vec<&str>, Vec<&str>) = (Vec::new(), Vec::new());
        for row in rows {
            tags.extend(tags_of(self.c, row.id)?);
            if row.matched && !matched.contains(&row.author.as_str()) {
                matched.push(&row.author);
            }
        }
        for row in rows {
            let a = row.author.as_str();
            if !row.matched && !matched.contains(&a) && !other.contains(&a) {
                other.push(a);
            }
        }
        let mut authors = matched.join(between);
        if !other.is_empty() {
            if !matched.is_empty() {
                authors.push_str(after_matched);
            }
            authors.push_str(&other.join(between));
        }
        let mut hits = rows.iter().filter(|r| r.matched);
        let first: Option<&Row> = if self.oldest_first {
            hits.next()
        } else {
            // Of several with the latest date, the one added first.
            let last = hits.next_back();
            last.and_then(|l| {
                rows.iter()
                    .find(|r| r.matched && r.timestamp == l.timestamp)
            })
        };
        let first = first.or(if self.oldest_first {
            rows.first()
        } else {
            rows.last()
        });
        let subject = first.map_or("", |r| r.subject.as_str());
        let mids = |want: bool| {
            rows.iter()
                .filter(|r| r.matched == want)
                .map(|r| r.mid.clone())
                .collect()
        };
        Ok(Summary {
            thread,
            timestamp: first.map_or(0, |r| r.timestamp),
            matched: rows.iter().filter(|r| r.matched).count(),
            total: rows.len(),
            files: rows.iter().map(|r| r.files).sum(),
            authors,
            subject: strip_re(subject).to_owned(),
            matched_ids: mids(true),
            other_ids: mids(false),
            tags: tags
                .iter()
                .map(|t| String::from_utf8_lossy(t).into_owned())
                .collect(),
        })
    }

    /// Files of matching messages; with `duplicate`, only the Nth of each.
    pub fn files(
        &self,
        window: Window,
        duplicate: Option<usize>,
        mut f: impl FnMut(FilePath) -> Result<()>,
    ) -> Result<()> {
        self.messages(window, |id, _| {
            let files = files_of(self.c, id)?;
            match duplicate {
                None => files.into_iter().try_for_each(&mut f),
                Some(n) => files
                    .into_iter()
                    .nth(n.saturating_sub(1))
                    .map_or(Ok(()), &mut f),
            }
        })
    }

    /// Tags of all matching messages, sorted.
    pub fn tags(&self) -> Result<Vec<Tag>> {
        let (cond, params) = self.condition(Plan::Sets);
        let sql = format!(
            "SELECT name FROM tagname WHERE EXISTS(SELECT 1 FROM tag JOIN message m ON m.id = tag.msg
             WHERE tag.tag = tagname.id AND {cond}) ORDER BY name"
        );
        let mut q = self.c.prepare(&sql)?;
        let rows = q.query_map(params_from_iter(params), |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

/// Removes one reply prefix, as mail programs write it in a few languages.
fn strip_re(subject: &str) -> &str {
    match subject.split_at_checked(4) {
        Some((p, rest))
            if ["re: ", "aw: ", "sv: ", "vs: "]
                .iter()
                .any(|r| p.eq_ignore_ascii_case(r)) =>
        {
            rest
        }
        _ => subject,
    }
}

/// Applies offset and limit.
struct Slice {
    skip: u64,
    left: Option<u64>,
}

impl Slice {
    fn new(w: Window, total: i64) -> Self {
        let skip = if w.offset < 0 {
            total + w.offset
        } else {
            w.offset
        };
        Slice {
            skip: skip.max(0) as u64,
            left: w.limit,
        }
    }
    fn take(&mut self) -> bool {
        if self.skip > 0 {
            self.skip -= 1;
            return false;
        }
        match &mut self.left {
            Some(0) => false,
            Some(n) => {
                *n -= 1;
                true
            }
            None => true,
        }
    }
    fn done(&self) -> bool {
        self.left == Some(0)
    }
}

impl Summary {
    pub fn text(&self) -> String {
        let date = reldate::format(self.timestamp, &Local::now());
        let files = if self.files != self.total {
            format!("({})", self.files)
        } else {
            String::new()
        };
        format!(
            "thread:{} {date:>12} [{}/{}{files}] {}; {} ({})",
            thread_name(self.thread),
            self.matched,
            self.total,
            sanitize(&self.authors),
            sanitize(&self.subject),
            self.tags.join(" ")
        )
    }

    /// `with_query` is off for the oldest output format, which lacked it.
    pub fn value(&self, with_query: bool) -> Value {
        let query = |ids: &[String]| match ids {
            [] => Value::Null,
            _ => Value::Str(ids.iter().map(|i| id_term(i)).collect::<Vec<_>>().join(" ")),
        };
        let mut entries = vec![
            ("thread", Value::Str(thread_name(self.thread))),
            ("timestamp", Value::Int(self.timestamp)),
            (
                "date_relative",
                Value::Str(reldate::format(self.timestamp, &Local::now())),
            ),
            ("matched", Value::Int(self.matched as i64)),
            ("total", Value::Int(self.total as i64)),
            ("authors", self.authors.as_str().into()),
            ("subject", self.subject.as_str().into()),
            (
                "query",
                Value::List(vec![query(&self.matched_ids), query(&self.other_ids)]),
            ),
            (
                "tags",
                Value::List(self.tags.iter().map(|t| t.as_str().into()).collect()),
            ),
        ];
        if !with_query {
            entries.retain(|(k, _)| *k != "query");
        }
        Value::Map(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::{IndexConfig, parse};
    use crate::query;
    use crate::store::{Added, Store};
    use crate::text::Tokenizer;

    /// id, references, day, sender, subject, body, path, tags
    type Msg = (
        &'static str,
        &'static str,
        i64,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
        &'static str,
    );

    fn store(msgs: &[Msg]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::create(dir.path()).unwrap();
        s.write(|tx| {
            for (id, refs, day, from, subject, body, path, tags) in msgs {
                let raw = format!("From: {from}\nTo: list@x.org\nSubject: {subject}\nMessage-ID: <{id}@x>\nReferences: {refs}\nList-Id: devs\n\n{body}");
                let cfg = IndexConfig { user_headers: vec![("List".into(), "List-Id".into())], as_text: vec![] };
                let mut doc = parse(raw.as_bytes(), &cfg, &mut Tokenizer::new()).unwrap();
                doc.timestamp = day * 86400 + 43200; // noon, so any time zone agrees
                let f = FilePath { dir: path.as_bytes().to_vec(), name: format!("{id}{day}").into_bytes() };
                if let Added::New(m) = tx.add_file(&f, &doc)? {
                    tx.set_tags(m, &tags.split_whitespace().map(|t| t.as_bytes().to_vec()).collect())?;
                    tx.set_properties(m, &[("k".into(), format!("v{id}"))], false)?;
                }
            }
            Ok(())
        })
        .unwrap();
        (dir, s)
    }

    const MAIL: &[Msg] = &[
        (
            "a",
            "",
            1,
            "Alice <a@x.org>",
            "Running plans",
            "wizard world",
            "in/cur",
            "inbox deleted",
        ),
        (
            "b",
            "<a@x>",
            2,
            "Bob <b@x.org>",
            "Re: Running plans",
            "a quick reply",
            "in/new",
            "inbox",
        ),
        (
            "b",
            "<a@x>",
            9,
            "Bob <b@x.org>",
            "Re: Running plans",
            "a quick reply",
            "arch/2020/cur",
            "",
        ),
        (
            "c",
            "",
            3,
            "Carol <c@x.org>",
            "other",
            "wizard world peace",
            "arch",
            "x",
        ),
    ];

    fn ids(s: &Store, q: &str) -> String {
        let node = query::parse(q, &["List".into()]).unwrap().node;
        let run = |plan: Plan| {
            s.read(|c| {
                let mut out: Vec<String> = Vec::new();
                Search::new(c, node.clone(), Exclude::False, &[]).each(plan, |id, _| {
                    let mid: String =
                        c.query_row("SELECT mid FROM message WHERE id = ?", [id], |r| r.get(0))?;
                    out.push(mid[..1].to_owned());
                    Ok(true)
                })?;
                out.sort();
                Ok(out.concat())
            })
            .unwrap()
        };
        let (sets, probe) = (run(Plan::Sets), run(Plan::Probe));
        assert_eq!(sets, probe, "both plans must agree: {q}");
        sets
    }

    #[test]
    fn matching() {
        let (_d, s) = store(MAIL);
        for (q, want) in [
            ("*", "abc"),
            ("tag:inbox", "ab"),
            ("-tag:inbox", "c"),
            ("tag:none", ""),
            ("not tag:none", "abc"),
            ("wizard", "ac"),
            ("wizards", "ac"),
            ("Wizards", ""),
            ("\"wizard world\"", "ac"),
            ("\"world wizard\"", ""),
            ("wiz*", "ac"),
            ("subject:run", "ab"),
            ("run", "ab"),
            ("from:alice", "a"),
            ("alice", "a"),
            ("body:alice", ""),
            ("to:list@x.org", "abc"),
            ("List:devs", "abc"),
            ("List:wizard", ""),
            ("devs", "abc"),
            ("id:a@x id:c@x", "ac"),
            ("path:in/cur", "a"),
            ("path:in", ""),
            ("path:in/**", "ab"),
            ("path:arch/**", "bc"),
            ("path:**", "abc"),
            ("folder:in", "ab"),
            ("folder:arch/2020", "b"),
            ("property:k=va", "a"),
            ("thread:0000000000000001", "ab"),
            ("tag:inbox xor wizard", "bc"),
            ("mimetype:text/plain and tag:x", "c"),
        ] {
            assert_eq!(ids(&s, q), want, "{q}");
        }
    }

    fn lines(s: &Store, q: &str, exclude: Exclude, w: Window) -> Vec<String> {
        s.read(|c| {
            let node = query::parse(q, &[]).unwrap().node;
            let search = Search::new(c, node, exclude, &["deleted".into()]);
            let mut out = Vec::new();
            search.summaries(w, (", ", "| "), |s| {
                out.push(s.text());
                Ok(())
            })?;
            Ok(out)
        })
        .unwrap()
    }

    #[test]
    fn exclusion_table() {
        let (_d, s) = store(MAIL);
        let counts = |q: &str, e| {
            let l = lines(&s, q, e, Window::default());
            l.iter()
                .find(|l| l.contains("Running"))
                .map_or(String::new(), |l| {
                    l[l.find('[').unwrap()..=l.find(']').unwrap()].to_owned()
                })
        };
        assert_eq!(counts("*", Exclude::True), "[1/2(3)]");
        assert_eq!(counts("*", Exclude::False), "[2/2(3)]");
        assert_eq!(counts("*", Exclude::All), "[1/1(2)]");
        assert_eq!(counts("*", Exclude::Flag), "[1/2(3)]");
        assert_eq!(counts("id:a@x", Exclude::Flag), "[0/2(3)]");
        assert_eq!(counts("id:a@x", Exclude::True), "");
        assert_eq!(
            counts("tag:inbox and not tag:deleted", Exclude::True),
            "[1/2(3)]"
        );
        assert_eq!(counts("tag:deleted", Exclude::True), "[1/2(3)]");
    }

    #[test]
    fn summaries_and_windows() {
        let (_d, s) = store(MAIL);
        let all = lines(&s, "*", Exclude::False, Window::default());
        assert_eq!(
            all,
            [
                "thread:0000000000000002   1970-01-04 [1/1] Carol; other (x)",
                "thread:0000000000000001   1970-01-03 [2/2(3)] Alice, Bob; Running plans (deleted inbox)",
            ]
        );
        let one = lines(&s, "from:bob", Exclude::False, Window::default());
        assert!(one[0].contains("] Bob| Alice; "), "{one:?}");
        let w = |offset, limit| lines(&s, "*", Exclude::False, Window { offset, limit });
        assert_eq!(w(1, None), all[1..]);
        assert_eq!(w(-1, None), all[1..]);
        assert_eq!(w(-9, Some(1)), all[..1]);
        assert_eq!(w(0, Some(0)), all[..0]);
    }

    #[test]
    fn counts_tags_files() {
        let (_d, s) = store(MAIL);
        s.read(|c| {
            let q = |t: &str| {
                Search::new(
                    c,
                    query::parse(t, &[]).unwrap().node,
                    Exclude::True,
                    &["deleted".into()],
                )
            };
            assert_eq!(
                (
                    q("*").count_messages()?,
                    q("*").count_threads()?,
                    q("*").count_files()?
                ),
                (2, 2, 3)
            );
            assert_eq!(q("tag:deleted").count_messages()?, 1);
            assert_eq!(q("*").tags()?, [b"inbox".to_vec(), b"x".to_vec()]);
            let mut files = Vec::new();
            q("tag:inbox").files(Window::default(), Some(2), |f| {
                files.push(f.dir);
                Ok(())
            })?;
            assert_eq!(files, [b"arch/2020/cur".to_vec()]);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn display_text() {
        assert_eq!(sanitize("a\tb\nc\x1b[1m"), "a b c?[1m");
        assert_eq!(strip_re("Re: Re: x"), "Re: x");
        assert_eq!(strip_re("été"), "été");
        assert_eq!(strip_re("AW: x"), "x");
        assert_eq!(strip_re("Fwd: x"), "Fwd: x");
    }

    #[test]
    fn same_date_shows_the_first_added() {
        let (_d, s) = store(&[
            ("a", "", 1, "A <a@x>", "first", "", "m", ""),
            ("b", "<a@x>", 1, "B <b@x>", "second", "", "m", ""),
        ]);
        assert!(lines(&s, "*", Exclude::False, Window::default())[0].contains("; first ("));
    }
}

//! Running queries: counts, thread summaries and lists (§8.6, §11.3, §11.5).

use crate::emit::Value;
use crate::error::Result;
use crate::query::{Node, id_term};
use crate::reldate;
use crate::set::Set;
pub use crate::store::thread_name;
use crate::store::{FilePath, MessageId, Tag, files_of, tags_of};
use jiff::ZonedDateTime;
use rusqlite::Connection;
use std::collections::BTreeSet;

/// What to do with messages that have an excluded tag (§8.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exclude {
    True,
    False,
    All,
    Flag,
}

/// The result of a query.
pub struct Search<'a> {
    c: &'a Connection,
    /// Matching messages, without those that are excluded.
    hits: Set,
    /// Messages with an excluded tag that the query does not mention.
    excluded: Set,
    exclude: Exclude,
    pub oldest_first: bool,
}

/// Up to this many matches are looked up one by one. For more it is quicker
/// to go through all messages in date order, which the index holds together.
const FEW: usize = 2000;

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

impl<'a> Search<'a> {
    pub fn new(
        c: &'a Connection,
        node: &Node,
        exclude: Exclude,
        exclude_tags: &[String],
    ) -> Result<Self> {
        let mut excluded = Set::default();
        if exclude != Exclude::False {
            for tag in exclude_tags.iter().filter(|t| !node.mentions(t)) {
                excluded.or(&Node::Tag(tag.clone()).matches(c)?);
            }
        }
        let mut hits = node.matches(c)?;
        if exclude != Exclude::Flag {
            hits.remove(&excluded);
        }
        Ok(Search {
            c,
            hits,
            excluded,
            exclude,
            oldest_first: false,
        })
    }

    pub fn is_match(&self, id: MessageId) -> bool {
        self.hits.contains(id)
    }

    pub fn is_excluded(&self, id: MessageId) -> bool {
        self.excluded.contains(id)
    }

    pub fn count_messages(&self) -> usize {
        self.hits.len()
    }

    pub fn count_threads(&self) -> Result<usize> {
        let mut threads = Set::default();
        self.each(|_, thread| {
            threads.insert(thread);
            Ok(true)
        })?;
        Ok(threads.len())
    }

    pub fn count_files(&self) -> Result<usize> {
        if self.hits.len() <= FEW {
            let mut n = 0;
            for id in self.hits.iter() {
                n += files_of(self.c, id)?.len();
            }
            return Ok(n);
        }
        let mut q = self.c.prepare("SELECT msg FROM file INDEXED BY file_msg")?;
        let mut rows = q.query([])?;
        let mut n = 0;
        while let Some(r) = rows.next()? {
            n += usize::from(self.hits.contains(r.get(0)?));
        }
        Ok(n)
    }

    /// Calls `f` with each match and its thread in order, until it returns
    /// false.
    fn each(&self, mut f: impl FnMut(MessageId, i64) -> Result<bool>) -> Result<()> {
        if self.hits.len() <= FEW {
            let mut found: Vec<(i64, MessageId, i64)> = Vec::new();
            let mut q = self
                .c
                .prepare_cached("SELECT ts, id, thread FROM message WHERE id = ?")?;
            for id in self.hits.iter() {
                found.push(q.query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?);
            }
            found.sort_unstable();
            if !self.oldest_first {
                found.reverse();
            }
            for (_, id, thread) in found {
                if !f(id, thread)? {
                    break;
                }
            }
            return Ok(());
        }
        let dir = if self.oldest_first { "ASC" } else { "DESC" };
        let mut q = self.c.prepare(&format!(
            "SELECT id, thread FROM message INDEXED BY message_ts WHERE ghost = 0 ORDER BY ts {dir}, id {dir}"
        ))?;
        let mut rows = q.query([])?;
        while let Some(r) = rows.next()? {
            let id = r.get(0)?;
            if self.hits.contains(id) && !f(id, r.get(1)?)? {
                break;
            }
        }
        Ok(())
    }

    /// Calls `f` for each matching message within the window.
    pub fn messages(
        &self,
        window: Window,
        mut f: impl FnMut(MessageId, String) -> Result<()>,
    ) -> Result<()> {
        let mut window = Slice::new(window, self.hits.len());
        let mut q = self
            .c
            .prepare_cached("SELECT mid FROM message WHERE id = ?")?;
        self.each(|id, _| {
            if window.take() {
                f(id, q.query_row([id], |r| r.get(0))?)?;
            }
            Ok(!window.done())
        })
    }

    /// Calls `f` for each matching thread within the window.
    pub fn threads(&self, window: Window, mut f: impl FnMut(i64) -> Result<()>) -> Result<()> {
        let total = if window.offset < 0 {
            self.count_threads()?
        } else {
            0
        };
        let mut window = Slice::new(window, total);
        let mut seen = Set::default();
        self.each(|_, thread| {
            if !seen.contains(thread) {
                seen.insert(thread);
                if window.take() {
                    f(thread)?;
                }
            }
            Ok(!window.done())
        })
    }

    /// Calls `f` with a summary of each matching thread, as it is found.
    pub fn summaries(
        &self,
        window: Window,
        separators: (&str, &str),
        mut f: impl FnMut(Summary) -> Result<()>,
    ) -> Result<()> {
        self.threads(window, |thread| {
            let rows = self.thread_rows(thread)?;
            f(self.summarize(thread, &rows, separators)?)
        })
    }

    /// The messages of a thread, oldest first.
    fn thread_rows(&self, thread: i64) -> Result<Vec<Row>> {
        let mut q = self.c.prepare_cached(
            "SELECT id, mid, ts, author, subject, (SELECT count(*) FROM file WHERE file.msg = m.id)
             FROM message m WHERE thread = ? AND ghost = 0 ORDER BY ts, id",
        )?;
        let rows = q.query_map([thread], |r| {
            let id = r.get(0)?;
            Ok(Row {
                id,
                mid: r.get(1)?,
                timestamp: r.get(2)?,
                author: r.get(3)?,
                subject: r.get(4)?,
                files: r.get::<_, u32>(5)? as usize,
                matched: self.hits.contains(id) && !self.excluded.contains(id),
            })
        })?;
        let mut rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        if self.exclude == Exclude::All {
            rows.retain(|r| !self.excluded.contains(r.id));
        }
        Ok(rows)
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
        let mut found = BTreeSet::new();
        if self.hits.len() <= FEW {
            for id in self.hits.iter() {
                found.extend(tags_of(self.c, id)?);
            }
            return Ok(found.into_iter().collect());
        }
        let mut names = self.c.prepare("SELECT id, name FROM tagname")?;
        let mut messages = self.c.prepare("SELECT msg FROM tag WHERE tag = ?")?;
        let mut rows = names.query([])?;
        while let Some(r) = rows.next()? {
            let mut with_tag = messages.query([r.get::<_, i64>(0)?])?;
            while let Some(m) = with_tag.next()? {
                if self.hits.contains(m.get(0)?) {
                    found.insert(r.get(1)?);
                    break;
                }
            }
        }
        Ok(found.into_iter().collect())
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
    fn new(w: Window, total: usize) -> Self {
        let total = total as i64;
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
        let date = reldate::format(self.timestamp, &ZonedDateTime::now());
        let files = if self.files == self.total {
            String::new()
        } else {
            format!("({})", self.files)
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
                Value::Str(reldate::format(self.timestamp, &ZonedDateTime::now())),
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
        Value::Map(entries.into_iter().map(|(k, v)| (k.into(), v)).collect())
    }
}

#[cfg(test)]
#[allow(clippy::format_collect, clippy::format_push_string)] // building test input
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
        let node = query::parse(
            q,
            &query::Scope {
                headers: vec!["List".into()],
                ..Default::default()
            },
        )
        .unwrap()
        .node;
        s.read(|c| {
            let mut out: Vec<String> = Vec::new();
            Search::new(c, &node, Exclude::False, &[])?.messages(Window::default(), |_, mid| {
                out.push(mid[..1].to_owned());
                Ok(())
            })?;
            out.sort();
            Ok(out.concat())
        })
        .unwrap()
    }

    #[test]
    fn many_matches_give_the_same_as_few() {
        // Above FEW the results come from a different scan.
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::create(dir.path()).unwrap();
        s.write(|tx| {
            for i in 0..FEW as i64 + 500 {
                let doc = crate::message::Doc {
                    mid: i.to_string(),
                    refs: if i % 3 > 0 {
                        vec![(i - i % 3).to_string()]
                    } else {
                        vec![]
                    },
                    timestamp: i * 7919 % 1000,
                    ..Default::default()
                };
                let f = FilePath {
                    dir: b"d".to_vec(),
                    name: i.to_string().into_bytes(),
                };
                if let Added::New(m) = tx.add_file(&f, &doc)? {
                    let tag: &[u8] = if i < 1000 { b"low" } else { b"high" };
                    tx.set_tags(m, &BTreeSet::from([tag.to_vec()]))?;
                }
            }
            Ok(())
        })
        .unwrap();
        s.read(|c| {
            for oldest in [true, false] {
                let get = |q: &str| -> Result<Vec<(i64, i64)>> {
                    let mut out = Vec::new();
                    let mut s = Search::new(
                        c,
                        &query::parse(q, &query::Scope::default())?.node,
                        Exclude::False,
                        &[],
                    )?;
                    s.oldest_first = oldest;
                    s.each(|id, thread| {
                        out.push((id, thread));
                        Ok(true)
                    })?;
                    assert_eq!(s.count_files()?, out.len());
                    let tags = s.tags()?;
                    assert_eq!(tags.len(), if q == "*" { 2 } else { 1 });
                    Ok(out)
                };
                let (all, low, high) = (get("*")?, get("tag:low")?, get("tag:high")?);
                assert_eq!((all.len(), low.len()), (FEW + 500, 1000));
                // Few candidates are checked one by one, many by scanning.
                assert_eq!(get("id:5 id:7 and tag:low")?.len(), 2);
                assert_eq!(get("id:5 id:7 and not tag:high")?.len(), 2);
                assert_eq!(get("not tag:low")?, high);
                assert_eq!(get("not tag:low and not tag:none")?, high);
                let of = |s: &[(i64, i64)]| {
                    all.iter()
                        .filter(|x| s.contains(x))
                        .copied()
                        .collect::<Vec<_>>()
                };
                assert_eq!(of(&low), low);
                assert_eq!(of(&high), high);
            }
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn long_queries() {
        let (_d, s) = store(MAIL);
        let q: String = (0..50_000).map(|i| format!("id:m{i} ")).collect();
        assert_eq!(ids(&s, &(q + "id:a@x")), "a");
        let q: String = (0..5_000).map(|i| format!("thread:{i:016x} ")).collect();
        assert_eq!(ids(&s, &q), "abc");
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
            let node = query::parse(q, &query::Scope::default()).unwrap().node;
            let search = Search::new(c, &node, exclude, &["deleted".into()])?;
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
                let node = query::parse(t, &query::Scope::default()).unwrap().node;
                Search::new(c, &node, Exclude::True, &["deleted".into()]).unwrap()
            };
            assert_eq!(
                (
                    q("*").count_messages(),
                    q("*").count_threads()?,
                    q("*").count_files()?
                ),
                (2, 2, 3)
            );
            assert_eq!(q("tag:deleted").count_messages(), 1);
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

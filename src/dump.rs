//! Backing up and restoring tags, properties and settings (§11.8). The format
//! is notmuch's, and is how users move between the two programs.

use crate::config::Config;
use crate::error::{Error, Result};
use crate::query::{self, Node, id_term};
use crate::search::sanitize;
use crate::store::{Store, Tag, find, tags_of};
use crate::tagop::{self, Change, TagOp, decode, encode};
use rusqlite::Connection;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

const HEADER: &str = "#notmuch-dump";
const VERSION: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    BatchTag,
    Sup,
}

/// Which kinds of data to read or write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct Include {
    pub config: bool,
    pub properties: bool,
    pub tags: bool,
    /// Whether `config` was asked for by name.
    pub any_setting: bool,
}

impl Include {
    pub const ALL: Include = Include {
        config: true,
        properties: true,
        tags: true,
        any_setting: false,
    };

    pub fn parse(names: &[String]) -> Result<Include> {
        let mut out = Include {
            config: false,
            properties: false,
            tags: false,
            any_setting: false,
        };
        for name in names {
            match name.as_str() {
                "config" => (out.config, out.any_setting) = (true, true),
                "properties" => out.properties = true,
                "tags" => out.tags = true,
                _ => {
                    return Err(Error::msg(format!(
                        "Error: unknown value for --include: {name}"
                    )));
                }
            }
        }
        Ok(if names.is_empty() { Self::ALL } else { out })
    }

    fn names(self) -> String {
        [
            (self.config, "config"),
            (self.properties, "properties"),
            (self.tags, "tags"),
        ]
        .iter()
        .filter(|(on, _)| *on)
        .map(|(_, n)| *n)
        .collect::<Vec<_>>()
        .join(",")
    }
}

/// What we complain about may come from a message or from another's dump.
fn warning(what: &str) -> String {
    format!("Warning: {}", sanitize(what))
}

macro_rules! warn {
    ($($arg:tt)*) => { eprintln!("{}", warning(&format!($($arg)*))) };
}

fn io_error(e: io::Error) -> Error {
    Error::Io("dump".into(), e)
}

/// Writes messages matching `query`, in order of message ID (DMP-8).
pub fn dump(
    store: &Store,
    node: &Node,
    format: Format,
    include: Include,
    out: &mut dyn Write,
) -> Result<()> {
    store.read(|c| {
        let name = if format == Format::Sup {
            "sup"
        } else {
            "batch-tag"
        };
        writeln!(out, "{HEADER} {name}:{VERSION} {}", include.names()).map_err(io_error)?;
        if include.config {
            let mut q = c.prepare("SELECT key, value FROM config ORDER BY key")?;
            let mut rows = q.query([])?;
            while let Some(r) = rows.next()? {
                let (k, v): (String, String) = (r.get(0)?, r.get(1)?);
                writeln!(out, "#@ {} {}", encode(k.as_bytes()), encode(v.as_bytes()))
                    .map_err(io_error)?;
            }
        }
        if !include.properties && !include.tags {
            return Ok(());
        }
        let mut messages: Vec<(String, i64)> = Vec::new();
        for id in node.matches(c)?.iter() {
            // The name notmuch would use, so that it can restore this (DMP-7).
            let mid = c
                .prepare_cached("SELECT ifnull(legacy, mid) FROM message WHERE id = ?")?
                .query_row([id], |r| r.get(0))?;
            messages.push((mid, id));
        }
        messages.sort();
        for (mid, id) in messages {
            write_message(c, &mid, id, format, include, out)?;
        }
        Ok(())
    })
}

fn write_message(
    c: &Connection,
    mid: &str,
    id: i64,
    format: Format,
    include: Include,
    out: &mut dyn Write,
) -> Result<()> {
    if format == Format::Sup && mid.starts_with('#') {
        // It would read back as a comment or a setting.
        warn!("the sup format cannot hold message {mid} (skipping)");
        return Ok(());
    }
    if include.tags {
        let tags = tags_of(c, id)?;
        match format {
            Format::BatchTag => {
                let tags: Vec<String> = tags.iter().map(|t| format!("+{}", encode(t))).collect();
                writeln!(out, "{} -- {}", tags.join(" "), id_term(mid)).map_err(io_error)?;
            }
            Format::Sup => {
                out.write_all(mid.as_bytes()).map_err(io_error)?;
                out.write_all(b" (").map_err(io_error)?;
                out.write_all(&tags.into_iter().collect::<Vec<_>>().join(&b' '))
                    .map_err(io_error)?;
                out.write_all(b")\n").map_err(io_error)?;
            }
        }
    }
    if include.properties {
        let mut q =
            c.prepare_cached("SELECT key, value FROM property WHERE msg = ? ORDER BY key, value")?;
        let mut line = String::new();
        let mut rows = q.query([id])?;
        while let Some(r) = rows.next()? {
            let (k, v): (String, String) = (r.get(0)?, r.get(1)?);
            let _ = write!(line, " {}={}", encode_key(&k), encode(v.as_bytes()));
        }
        if !line.is_empty() {
            writeln!(out, "#= {}{line}", encode(mid.as_bytes())).map_err(io_error)?;
        }
    }
    Ok(())
}

/// A key cannot contain `=`, but one from elsewhere might.
fn encode_key(k: &str) -> String {
    encode(k.as_bytes()).replace('=', "%3d")
}

pub struct RestoreOptions<'a> {
    pub accumulate: bool,
    /// `None` detects the format.
    pub format: Option<Format>,
    pub include: Include,
    /// Mail root, if file names should follow the tags.
    pub sync: Option<&'a Path>,
}

/// Everything read from a dump.
#[derive(Default)]
struct Parsed {
    config: Vec<(String, String)>,
    properties: Vec<(String, Vec<(String, String)>)>,
    tags: Vec<(String, Vec<TagOp>)>,
}

/// Restores a dump. Bad lines are reported and skipped (RST-2).
pub fn restore(store: &mut Store, input: impl Read, o: &RestoreOptions) -> Result<()> {
    let parsed = read(input, o)?;
    store.write(|tx| {
        for (k, v) in &parsed.config {
            // Others can hide mail or change files, and a dump may not be one's
            // own. Saved searches do nothing until they are used.
            let harmless = k.starts_with("query.") || k.starts_with("squery.");
            if !harmless && !o.include.any_setting {
                warn!(
                    "the setting {} was not restored. Use --include=config if you trust it.",
                    sanitize(k)
                );
                continue;
            }
            let ok =
                Config::check_database_key(k).and_then(|()| Config::check_database_value(k, v));
            match ok {
                Ok(()) => {
                    if !harmless {
                        eprintln!("Restored setting: {}={}", sanitize(k), sanitize(v));
                    }
                    tx.set_config(k, v)?;
                }
                Err(e) => warn!("{e} (skipping)"),
            }
        }
        // Several lines may name one message; all of them count.
        let mut seen = HashSet::new();
        for (mid, props) in &parsed.properties {
            match find(tx, mid)? {
                Some(msg) => {
                    let again = !seen.insert(msg);
                    tx.set_properties(msg, props, again || o.accumulate)?;
                }
                None => warn!("cannot apply properties to missing message: {mid}"),
            }
        }
        Ok(())
    })?;
    let changes = store.read(|c| {
        let mut out = Vec::new();
        for (mid, ops) in parsed.tags {
            match find(c, &mid)? {
                Some(msg) => out.push(Change {
                    msg,
                    clear: !o.accumulate,
                    ops,
                }),
                None => warn!("cannot apply tags to missing message: {mid}"),
            }
        }
        Ok(out)
    })?;
    tagop::change(store, &changes, o.sync)
}

fn read(input: impl Read, o: &RestoreOptions) -> Result<Parsed> {
    let mut input = BufReader::new(input);
    let zipped = input
        .fill_buf()
        .map_err(io_error)?
        .starts_with(&[0x1f, 0x8b]);
    let mut lines: Box<dyn BufRead> = if zipped {
        Box::new(BufReader::new(flate2::bufread::MultiGzDecoder::new(input)))
    } else {
        Box::new(input)
    };
    let mut out = Parsed::default();
    let mut format = o.format;
    let mut line = Vec::new();
    loop {
        line.clear();
        if lines.read_until(b'\n', &mut line).map_err(io_error)? == 0 {
            return Ok(out);
        }
        let text = line.trim_ascii_end();
        let shown = || String::from_utf8_lossy(text).into_owned();
        if let Some(rest) = text.strip_prefix(b"#@ ") {
            match (o.include.config, pair(rest, b' ')) {
                (true, Some((k, v))) => out.config.push((k, v)),
                (true, None) => {
                    warn!("cannot parse config line: {} (skipping)", shown());
                }
                _ => {}
            }
        } else if let Some(rest) = text.strip_prefix(b"#= ") {
            match (o.include.properties, properties(rest)) {
                (true, Some(p)) => out.properties.push(p),
                (true, None) => warn!("cannot parse property line: {} (skipping)", shown()),
                _ => {}
            }
        } else if text.starts_with(HEADER.as_bytes()) {
            check_header(&shown(), &mut format)?;
        } else if !text.is_empty() && !text.starts_with(b"#") && o.include.tags {
            let format = *format.get_or_insert_with(|| detect(text));
            match tag_line(text, format) {
                Ok(t) => out.tags.extend(t),
                Err(e) => warn!("{e} (skipping)"),
            }
        }
    }
}

fn check_header(line: &str, format: &mut Option<Format>) -> Result<()> {
    let kind = line.split_whitespace().nth(1).unwrap_or_default();
    let (name, version) = kind.split_once(':').unwrap_or((kind, ""));
    let found = match name {
        "sup" => Format::Sup,
        "batch-tag" => Format::BatchTag,
        _ => return Err(Error::msg(format!("Error: unknown dump format: {line}"))),
    };
    if version.parse::<u32>().is_ok_and(|v| v > VERSION) {
        return Err(Error::msg(format!(
            "Error: this dump is from a newer version: {line}"
        )));
    }
    format.get_or_insert(found);
    Ok(())
}

/// Dumps from before the header existed (RST-5).
fn detect(line: &[u8]) -> Format {
    let batch = matches!(line.first(), Some(b'+' | b'-' | b' '));
    if !batch && line.ends_with(b")") {
        Format::Sup
    } else {
        Format::BatchTag
    }
}

fn utf8(bytes: &[u8]) -> Option<String> {
    String::from_utf8(decode(bytes)?).ok()
}

fn pair(text: &[u8], separator: u8) -> Option<(String, String)> {
    let at = text.iter().position(|&b| b == separator)?;
    Some((utf8(&text[..at])?, utf8(&text[at + 1..])?))
}

fn properties(text: &[u8]) -> Option<(String, Vec<(String, String)>)> {
    let mut words = text.split(|&b| b == b' ').filter(|w| !w.is_empty());
    let mid = utf8(words.next()?)?;
    Some((mid, words.map(|w| pair(w, b'=')).collect::<Option<_>>()?))
}

fn tag_line(text: &[u8], format: Format) -> Result<Option<(String, Vec<TagOp>)>> {
    if format == Format::Sup {
        let bad = || Error::msg(format!("cannot parse: {}", String::from_utf8_lossy(text)));
        // The ID itself may hold spaces and parentheses, so look from the end.
        let open = text.windows(2).rposition(|w| w == b" (").ok_or_else(bad)?;
        let tags = text[open + 2..].strip_suffix(b")").ok_or_else(bad)?;
        let mid = std::str::from_utf8(&text[..open]).map_err(|_| bad())?;
        let ops = tags
            .split(|&b| b == b' ')
            .filter(|t| !t.is_empty())
            .map(|t| TagOp::Add(Tag::from(t)))
            .collect();
        return Ok(Some((mid.to_owned(), ops)));
    }
    let Some(line) = tagop::parse_line(text)? else {
        return Ok(None);
    };
    match query::parse(line.query, &query::Scope::default())?.node {
        Node::Ids(mut ids) if ids.len() == 1 => Ok(Some((ids.remove(0), line.ops))),
        _ => Err(Error::msg(format!("not an id query: {}", line.query))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Doc;
    use crate::store::{Added, FilePath};

    fn store(mids: &[&str]) -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::create(dir.path()).unwrap();
        s.write(|tx| {
            for (i, mid) in mids.iter().enumerate() {
                let doc = Doc {
                    mid: mid.to_string(),
                    legacy: crate::header::legacy_id(mid),
                    ..Doc::default()
                };
                let f = FilePath {
                    dir: b"m".to_vec(),
                    name: i.to_string().into_bytes(),
                };
                assert!(matches!(tx.add_file(&f, &doc)?, Added::New(_)));
            }
            Ok(())
        })
        .unwrap();
        (dir, s)
    }
    fn dumped(s: &Store, format: Format) -> String {
        let mut out = Vec::new();
        dump(s, &Node::All, format, Include::ALL, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }
    fn load(s: &mut Store, text: impl AsRef<[u8]>, accumulate: bool) -> Result<()> {
        restore(
            s,
            text.as_ref(),
            &RestoreOptions {
                accumulate,
                format: None,
                include: Include::ALL,
                sync: None,
            },
        )
    }

    const DUMP: &str = "#notmuch-dump batch-tag:3 config,properties,tags
#@ query.name from%3abob
 -- id:\"a b\"
+flagged +n%20w +%ff%0a -- id:\"q\"\"u)ote@x\"
+inbox -- id:z@x
#= z@x k=v%20w k=v2
";

    #[test]
    fn round_trip() {
        let (_d, mut s) = store(&["z@x", "a b", "q\"u)ote@x"]);
        load(&mut s, DUMP, false).unwrap();
        assert_eq!(dumped(&s, Format::BatchTag), DUMP);
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(DUMP.replace("+inbox", "+zipped").as_bytes())
            .unwrap();
        load(&mut s, z.finish().unwrap(), false).unwrap();
        assert!(dumped(&s, Format::BatchTag).contains("+zipped -- id:z@x"));
    }

    #[test]
    fn replace_accumulate_and_bad_lines() {
        let (_d, mut s) = store(&["a@x", "b@x"]);
        load(&mut s, "+one -- id:a@x\n+keep -- id:b@x\n", false).unwrap();
        load(
            &mut s,
            "+two -- id:a@x\n+x -- id:unknown\n+x -- tag:one\ngarbage\n+%zz -- id:b@x\n+x -- *\n",
            false,
        )
        .unwrap();
        assert!(dumped(&s, Format::BatchTag).ends_with("\n+two -- id:a@x\n+keep -- id:b@x\n"));
        load(&mut s, "+three -- id:a@x\n", true).unwrap();
        assert!(dumped(&s, Format::BatchTag).contains("\n+three +two -- id:a@x\n"));
    }

    #[test]
    fn sup_format() {
        let (_d, mut s) = store(&["a (b)@x", "c@x"]);
        load(&mut s, "a (b)@x (one two)\nc@x ()\n", false).unwrap();
        assert_eq!(
            dumped(&s, Format::Sup),
            "#notmuch-dump sup:3 config,properties,tags\na (b)@x (one two)\nc@x ()\n"
        );
    }

    #[test]
    fn long_ids_use_the_name_notmuch_knows() {
        let long = "x".repeat(200);
        let (_d, mut s) = store(&[&long]);
        let legacy = crate::header::legacy_id(&long).unwrap();
        load(
            &mut s,
            format!("+old -- id:{legacy}\n#= {legacy} k=v\n"),
            false,
        )
        .unwrap();
        let out = dumped(&s, Format::BatchTag);
        assert!(
            out.contains(&format!("+old -- id:{legacy}\n#= {legacy} k=v\n")),
            "{out}"
        );
        load(&mut s, format!("+new -- id:{long}\n"), false).unwrap();
        assert!(dumped(&s, Format::BatchTag).contains("+new -- "));
    }

    #[test]
    fn headers_and_versions() {
        let (_d, mut s) = store(&["a@x"]);
        assert!(load(&mut s, "#notmuch-dump batch-tag:4 tags\n", false).is_err());
        assert!(load(&mut s, "#notmuch-dump other:1\n", false).is_err());
        load(&mut s, "#notmuch-dump batch-tag:1\n+v1 -- id:a@x\n", false).unwrap();
        assert!(dumped(&s, Format::BatchTag).contains("+v1"));
        assert!(Include::parse(&["bogus".into()]).is_err());
    }

    #[test]
    fn mail_and_dumps_cannot_plant_settings() {
        let id = "#@ database.hook_dir /evil";
        let (_d, mut s) = store(&[id]);
        let text = dumped(&s, Format::Sup);
        assert!(!text.contains("hook_dir"), "{text}");
        assert!(dumped(&s, Format::BatchTag).contains("id:\"#@ database"));
        load(&mut s, "#@ database.hook_dir /evil\n#@ query.ok x\n", false).unwrap();
        assert_eq!(
            s.config().unwrap().into_keys().collect::<Vec<_>>(),
            ["query.ok"]
        );
    }

    #[test]
    fn settings_need_to_be_asked_for() {
        let (_d, mut s) = store(&["a@x"]);
        let text =
            "#@ new.ignore /./\n#@ search.exclude_tags inbox\n#@ query.q x\n#@ index.as_text /(/\n";
        load(&mut s, text, false).unwrap();
        let keys = |s: &Store| s.config().unwrap().into_keys().collect::<Vec<_>>();
        assert_eq!(keys(&s), ["query.q"]);
        let include = Include::parse(&["config".into()]).unwrap();
        let o = RestoreOptions {
            accumulate: false,
            format: None,
            include,
            sync: None,
        };
        restore(&mut s, text.as_bytes(), &o).unwrap();
        // One that would make every later command fail is refused even so.
        assert_eq!(keys(&s), ["new.ignore", "query.q", "search.exclude_tags"]);
    }

    #[test]
    fn warnings_do_not_control_the_terminal() {
        assert_eq!(
            warning("cannot use \x1b]0;x\x07"),
            "Warning: cannot use ?]0;x?"
        );
    }
}

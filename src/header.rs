//! Raw header fields and the ID rules (§4.1).
//!
//! We read these ourselves because a wrong Message-ID loses that message's
//! tags on migration, and general mail parsers differ from notmuch on
//! malformed ones.

use sha1::{Digest, Sha1};
use std::fmt::Write as _;

/// notmuch replaces longer IDs with a hash (DAT-8).
const NOTMUCH_MAX_ID: usize = 189;
/// Limits on hostile input (IDX-5).
pub const MAX_HEADER_BYTES: usize = 1 << 20;
/// One message can join this many threads. Real threads that are longer hold
/// together, because each message repeats most of its parent's references.
pub const MAX_REFERENCES: usize = 100;

/// The fields of one header block, unparsed.
#[derive(Default)]
pub struct Fields<'a> {
    fields: Vec<(&'a [u8], &'a [u8])>,
}

fn field(line: &[u8]) -> Option<(&[u8], usize)> {
    let colon = line.iter().position(|&b| b == b':')?;
    let name = line[..colon].trim_ascii_end();
    let ok = !name.is_empty() && name.iter().all(|b| (0x21..=0x7e).contains(b));
    ok.then_some((name, colon + 1))
}

impl<'a> Fields<'a> {
    /// Reads fields up to the first blank line. Returns `None` if the first
    /// line is not a field. Later lines that are not fields are skipped, and
    /// so is everything past [`MAX_HEADER_BYTES`].
    pub fn read(raw: &'a [u8]) -> Option<Self> {
        let raw = &raw[..raw.len().min(MAX_HEADER_BYTES)];
        let mut fields: Vec<(&[u8], &[u8])> = Vec::new();
        let mut pos = 0;
        let mut open: Option<(&[u8], usize)> = None;
        loop {
            let end = raw[pos..]
                .iter()
                .position(|&b| b == b'\n')
                .map_or(raw.len(), |n| pos + n + 1);
            let line = &raw[pos..end];
            let folded = matches!(line.first(), Some(b' ' | b'\t'));
            if !(folded && open.is_some()) {
                if let Some((name, from)) = open.take() {
                    fields.push((name, &raw[from..pos]));
                }
                if line.trim_ascii().is_empty() {
                    break;
                }
                match field(line) {
                    Some((name, n)) => open = Some((name, pos + n)),
                    None if fields.is_empty() => return None,
                    None => {}
                }
            }
            pos = end;
        }
        (!fields.is_empty()).then_some(Fields { fields })
    }

    /// The first field with this name.
    pub fn first(&self, name: &str) -> Option<&'a [u8]> {
        self.all(name).next()
    }

    /// The first field with this name, and the name as the mail writes it.
    pub fn named(&self, name: &str) -> Option<(String, &'a [u8])> {
        let (written, _) = self
            .fields
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))?;
        let written = String::from_utf8_lossy(written).into_owned();
        Some((written, self.first(name)?))
    }

    /// Every field with this name, in order.
    pub fn all<'n>(&self, name: &'n str) -> impl Iterator<Item = &'a [u8]> + use<'a, 'n, '_> {
        self.fields
            .iter()
            .filter(move |(n, _)| n.eq_ignore_ascii_case(name.as_bytes()))
            // A NUL ends the value, as in notmuch. It must not reach an ID,
            // where it would split one entry of `--format=text0` in two.
            .map(|(_, v)| v.split(|b| *b == 0).next().unwrap_or_default())
    }

    /// A file is mail if From, To or Subject says something.
    pub fn is_mail(&self) -> bool {
        ["From", "To", "Subject"]
            .iter()
            .any(|n| self.first(n).is_some_and(|v| !v.trim_ascii().is_empty()))
    }
}

/// The `Content-*` fields of a header block, as they are.
pub fn content_fields(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, value) in Fields::read(raw).unwrap_or_default().fields {
        let start = name.get(..8).unwrap_or_default();
        if start.eq_ignore_ascii_case(b"content-") {
            out.extend_from_slice(name);
            out.push(b':');
            out.extend_from_slice(value);
        }
    }
    if !out.is_empty() && !out.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

/// Skips white space and nested `(comments)`.
fn skip_comments(mut v: &[u8]) -> &[u8] {
    loop {
        v = v.trim_ascii_start();
        if v.first() != Some(&b'(') {
            return v;
        }
        let mut depth = 0usize;
        let mut end = v.len();
        let mut escaped = false;
        for (i, b) in v.iter().enumerate() {
            match b {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = i + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
        v = &v[end..];
    }
}

/// Removes blanks. Of two in a row the second is kept, as notmuch does.
fn without_space(v: &[u8]) -> String {
    let mut kept = Vec::with_capacity(v.len());
    let mut v = v.iter();
    while let Some(&b) = v.next() {
        if matches!(b, b' ' | b'\t') {
            kept.extend(v.next());
        } else {
            kept.push(b);
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Finds the next `<id>` and returns it with the text after it. The text is
/// `None` when there is nothing left. An ID that never ends runs to the end
/// of the field; one of a single byte is not an ID.
fn next_id(v: &[u8]) -> (Option<String>, Option<&[u8]>) {
    let v = skip_comments(v);
    let Some(start) = v.iter().position(|&b| b == b'<') else {
        return (None, None);
    };
    let v = skip_comments(&v[start + 1..]);
    let (id, rest) = match v.iter().position(|&b| b == b'>') {
        Some(end) if end > 1 => (Some(&v[..end]), Some(&v[end + 1..])),
        Some(end) => (None, Some(&v[end + 1..])),
        None => (Some(v).filter(|v| !v.is_empty()), None),
    };
    (id.map(without_space).filter(|id| !id.is_empty()), rest)
}

fn unfold(value: &[u8]) -> Vec<u8> {
    value
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect()
}

/// The ID in a Message-ID field, or `None` if it is empty. The odd cases
/// follow notmuch, as observed on thousands of random values, so that its
/// tags still find their messages.
pub fn parse_message_id(value: &[u8]) -> Option<String> {
    let line = unfold(value);
    let line = line.trim_ascii();
    next_id(line)
        .0
        .or_else(|| Some(String::from_utf8_lossy(line).into_owned()).filter(|v| !v.is_empty()))
}

/// The IDs in a References or In-Reply-To field. Only bracketed IDs count.
/// Of more than [`MAX_REFERENCES`], keeps the first, which is the thread's
/// root, and the last, which are the closest ancestors.
pub fn parse_references(value: &[u8]) -> Vec<String> {
    let line = unfold(value);
    let mut rest = Some(line.trim_ascii());
    let mut ids = Vec::new();
    while let Some(v) = rest {
        let (id, after) = next_id(v);
        ids.extend(id);
        rest = after;
    }
    if ids.len() > MAX_REFERENCES {
        ids.drain(1..ids.len() - (MAX_REFERENCES - 1));
    }
    ids
}

/// Whether an In-Reply-To value is exactly one well-formed `<id>` (THR-7).
pub fn is_single_id(value: &[u8]) -> bool {
    let v = value.trim_ascii();
    v.len() > 2
        && v.starts_with(b"<")
        && v.ends_with(b">")
        && !v[1..v.len() - 1].iter().any(|b| b"<> \t\r\n".contains(b))
}

fn sha1_id(parts: &[&[u8]]) -> String {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    let mut id = String::from("notmuch-sha1-");
    for b in h.finalize() {
        let _ = write!(id, "{b:02x}");
    }
    id
}

/// A short hash of a file's bytes.
pub fn file_hash(file: &[u8]) -> i64 {
    let hash = Sha1::digest(file);
    i64::from_le_bytes(std::array::from_fn(|i| hash[i]))
}

/// The ID for a file without one (DAT-6).
pub fn file_id(file: &[u8]) -> String {
    sha1_id(&[file])
}

/// What notmuch calls a message with an over-long ID (DAT-8). Its hash covers
/// the string's trailing NUL; reproduced here only so that tags can migrate.
pub fn legacy_id(id: &str) -> Option<String> {
    (id.len() > NOTMUCH_MAX_ID).then(|| sha1_id(&[id.as_bytes(), b"\0"]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn message_ids_as_observed() {
        for (value, want) in [
            ("<a b@x>", "ab@x"),
            ("<<c@x>", "<c@x"),
            ("<d@x>>", "d@x"),
            ("e@x", "e@x"),
            ("f@x (comment)", "f@x (comment)"),
            ("(c1) <g@x>", "g@x"),
            ("\"q\"@x", "\"q\"@x"),
            ("<h@x> <i@x>", "h@x"),
            ("<>", "<>"),
            ("<j", "j"),
            ("k l", "k l"),
            ("<m@[1.2.3.4]>", "m@[1.2.3.4]"),
            ("<n@x\r\n y>", "n@xy"),
            ("<o(p)q@x>", "o(p)q@x"),
            ("<\"r s\"@x>", "\"rs\"@x"),
            ("<<s>@t>", "<s"),
            ("<v>", "<v>"),
            ("<w@x>.junk", "w@x"),
            ("<abcd>", "abcd"),
            ("<a.b>", "a.b"),
            ("<\u{e9}>", "\u{e9}"),
            ("<1 >", "1"),
            ("<@>", "<@>"),
            ("<:", ":"),
            ("<", "<"),
            ("junk <a@b> more", "a@b"),
            (",@<acd@x]", "acd@x]"),
            ("x](;<a)b", "a)b"),
            ("()(<a@b>", "()(<a@b>"),
            ("<(c)a@b>", "a@b"),
            ("<(>(.@b>]>", "<(>(.@b>]>"),
            ("<.\n \t@b>", ".\t@b"),
        ] {
            assert_eq!(
                parse_message_id(value.as_bytes()).as_deref(),
                Some(want),
                "{value}"
            );
        }
        assert_eq!(parse_message_id(b" \r\n"), None);
        assert_eq!(
            parse_message_id(b"((unclosed").as_deref(),
            Some("((unclosed")
        );
    }

    #[test]
    fn references_as_observed() {
        for (value, want) in [
            ("<a@r1> <b@r1>", vec!["a@r1", "b@r1"]),
            ("c@r2 d@r2", vec![]),
            ("<e @r3>", vec!["e@r3"]),
            ("\"phr\" <f@r4>, <g@r4>", vec!["f@r4", "g@r4"]),
            ("<h@r5><i@r5>", vec!["h@r5", "i@r5"]),
            ("text about <j@r6>; k@r6", vec!["j@r6"]),
            ("<l@r7", vec!["l@r7"]),
            ("(cmt <m@r8>) <n@r8>", vec!["n@r8"]),
            ("<p@r9> junk <q@r9", vec!["p@r9", "q@r9"]),
            ("<<s@r10>>", vec!["<s@r10"]),
        ] {
            assert_eq!(parse_references(value.as_bytes()), want, "{value}");
        }
    }

    #[test]
    fn single_id() {
        assert!(is_single_id(b" <a@x>\r\n"));
        for v in ["", "<>", "a@x", "<a@x> <b@x>", "Mail of Monday <a@x>"] {
            assert!(!is_single_id(v.as_bytes()), "{v}");
        }
    }

    #[test]
    fn hashes() {
        assert_eq!(
            file_id(b"abc"),
            "notmuch-sha1-a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(legacy_id(&"x".repeat(189)), None);
        let id = "x".repeat(190);
        assert_eq!(legacy_id(&id), Some(file_id(format!("{id}\0").as_bytes())));
    }

    #[test]
    fn fields() {
        let f = Fields::read(
            b"From: a\r\ngarbage\r\nSubject: one\r\n two\r\nsubject: 2\r\n\r\nTo: body",
        )
        .unwrap();
        assert_eq!(f.first("SUBJECT"), Some(&b" one\r\n two\r\n"[..]));
        assert_eq!(f.all("subject").count(), 2);
        assert_eq!(f.first("To"), None);
        for bad in [
            "",
            "\nFrom: x\n",
            " lead\nFrom: x\n",
            "garbage line\nFrom: x\n",
            ":\n",
        ] {
            assert!(Fields::read(bad.as_bytes()).is_none(), "{bad:?}");
        }
        let mail = |s: &str| Fields::read(s.as_bytes()).is_some_and(|f| f.is_mail());
        assert!(mail("To: x") && mail("Subject: y\n") && mail("From: z\ngarbage\n"));
        assert!(
            !mail("Foo: bar\n")
                && !mail("From:\nSubject: \nMessage-ID: <a@x>\n")
                && !mail("Date: now\n")
        );
    }

    #[test]
    fn nul_ends_a_value() {
        let f = Fields::read(b"From: a@b\nMessage-ID: <a\0b@x>\nSubject: \0x\n\nhi").unwrap();
        assert_eq!(
            parse_message_id(f.first("Message-ID").unwrap()).unwrap(),
            "a"
        );
        assert_eq!(f.first("Subject"), Some(&b" "[..]));
    }

    #[test]
    fn references_are_limited() {
        let all: Vec<String> = (0..5000).map(|i| format!("<{i}@x>")).collect();
        let ids = parse_references(all.join(" ").as_bytes());
        // The thread's root, and the closest ancestors.
        assert_eq!(ids.len(), 100);
        assert_eq!(
            (ids[0].as_str(), ids[1].as_str(), ids[99].as_str()),
            ("0@x", "4901@x", "4999@x")
        );
    }
}

//! Turns the bytes of a mail file into a [`Doc`] ready to store (§5).

use crate::error::{IoContext, Result};
use crate::header::{self, Fields};
use crate::text::{self, Tokenizer};
use mail_parser::{HeaderForm, MessageParser, MessageRef, PartKind};
use regex::Regex;
use std::borrow::Cow;
use std::fmt;
use std::io::Read;
use std::path::Path;

/// Limits on hostile input (IDX-5).
const MAX_DEPTH: usize = 64;
const MAX_PARTS: usize = 10_000;
const MAX_UNZIPPED: u64 = 256 << 20;

/// Text columns of the index, in schema order.
pub const COLUMNS: [&str; 7] = [
    "body",
    "from",
    "to",
    "subject",
    "attachment",
    "mimetype",
    "header",
];
const BODY: usize = 0;
const FROM: usize = 1;
const TO: usize = 2;
const SUBJECT: usize = 3;
const ATTACHMENT: usize = 4;
const MIMETYPE: usize = 5;
const HEADER: usize = 6;

/// Settings that change what is indexed.
#[derive(Debug, Clone, Default)]
pub struct IndexConfig {
    /// `index.header.<Prefix>`: (prefix, header name).
    pub user_headers: Vec<(String, String)>,
    /// `index.as_text`: attachment types to index as text.
    pub as_text: Vec<Regex>,
}

/// Everything the store needs to know about one file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Doc {
    pub mid: String,
    /// Tells whether two files are identical.
    pub hash: i64,
    /// notmuch's name for a message with an over-long ID.
    pub legacy: Option<String>,
    /// Referenced IDs, oldest first, without duplicates or the message itself.
    pub refs: Vec<String>,
    /// The message this one replies to (THR-7).
    pub parent: Option<String>,
    /// Seconds since the epoch; 0 if there is no usable date.
    pub timestamp: i64,
    /// Decoded headers.
    pub from: String,
    pub subject: String,
    /// The sender as shown in search results (SRC-6).
    pub author: String,
    /// Tokens for each of [`COLUMNS`].
    pub columns: [String; 7],
    pub attachment: bool,
    pub signed: bool,
    pub encrypted: bool,
}

/// Mail files may be gzipped.
pub fn unzip(raw: &[u8]) -> Option<Cow<'_, [u8]>> {
    if !raw.starts_with(&[0x1f, 0x8b]) {
        return Some(Cow::Borrowed(raw));
    }
    let mut out = Vec::new();
    flate2::read::MultiGzDecoder::new(raw)
        .take(MAX_UNZIPPED)
        .read_to_end(&mut out)
        .ok()?;
    Some(Cow::Owned(out))
}

/// Removes an mbox `From ` line. `None` if the file holds several messages.
fn strip_mbox(raw: &[u8]) -> Option<&[u8]> {
    if !raw.starts_with(b"From ") {
        return Some(raw);
    }
    let line_end = |from: usize| {
        raw[from..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|n| from + n + 1)
    };
    let start = line_end(0)?;
    let blank_line = |line: &[u8]| line.trim_ascii().is_empty();
    let mut pos = start;
    let mut after_blank = false;
    while let Some(next) = line_end(pos) {
        if after_blank && raw[pos..].starts_with(b"From ") {
            // A real separator is followed by a header, which prose rarely
            // is. Look only as far as the next blank line, and carry on from
            // there, so that no text is read twice.
            let mut end = next;
            while let Some(n) = line_end(end).filter(|&n| !blank_line(&raw[end..n])) {
                end = n;
            }
            if Fields::read(&raw[next..end]).is_some_and(|f| f.is_mail()) {
                return None;
            }
            after_blank = false;
            pos = end;
            continue;
        }
        after_blank = blank_line(&raw[pos..next]);
        pos = next;
    }
    Some(&raw[start..])
}

/// A header as UTF-8. Some programs write others without saying so, and then
/// Windows-1252 is the best guess.
fn as_utf8(value: &[u8]) -> Cow<'_, [u8]> {
    if std::str::from_utf8(value).is_ok() {
        Cow::Borrowed(value)
    } else {
        let (text, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(value);
        Cow::Owned(text.into_owned().into_bytes())
    }
}

/// The start of a mail file, with at least all its headers.
pub fn read_head(path: &Path) -> Result<Vec<u8>> {
    let read = |limit: u64| -> Result<Vec<u8>> {
        let mut head = Vec::new();
        let file = std::fs::File::open(path).at(path)?;
        file.take(limit).read_to_end(&mut head).at(path)?;
        Ok(head)
    };
    // Most headers fit in the first step.
    let first = 16 << 10;
    let mut head = read(first)?;
    if head.len() as u64 == first && !head.windows(2).any(|w| w == b"\n\n") {
        head = read(header::MAX_HEADER_BYTES as u64)?;
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        let file = std::fs::read(path).at(path)?;
        head = unzip(&file).unwrap_or_default().into_owned();
    }
    let start = after_mbox_line(&head);
    head.drain(..start);
    Ok(head)
}

/// A header value as text.
pub fn decode_text(value: &[u8]) -> String {
    // Unfolding removes only the line break (RFC 5322); mail-parser would also
    // drop the blanks after it.
    let line: Vec<u8> = as_utf8(value)
        .iter()
        .copied()
        .filter(|b| !matches!(b, b'\r' | b'\n'))
        .collect();
    let parsed = HeaderForm::Text.parse(&line);
    parsed
        .value()
        .as_text()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// A person, or a named group of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Address {
    Mailbox(Mailbox),
    Group(String, Vec<Mailbox>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Mailbox {
    pub name: String,
    pub address: String,
}

/// Characters with a meaning in address lists.
pub fn is_special(c: char) -> bool {
    "()<>[]:;@\\,.\"".contains(c)
}

/// A name as it may stand in a header.
fn quoted(name: &str) -> Cow<'_, str> {
    if !name.contains(is_special) {
        return Cow::Borrowed(name);
    }
    let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
    Cow::Owned(format!("\"{escaped}\""))
}

impl fmt::Display for Mailbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match (self.name.as_str(), self.address.as_str()) {
            ("", a) => f.write_str(a),
            (n, "") => f.write_str(n),
            (n, a) => write!(f, "{} <{a}>", quoted(n)),
        }
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Address::Mailbox(m) => m.fmt(f),
            Address::Group(name, members) => {
                let members: Vec<String> = members.iter().map(Mailbox::to_string).collect();
                write!(f, "{}: {};", quoted(name), members.join(", "))
            }
        }
    }
}

fn mailboxes<'m>(run: impl Iterator<Item = mail_parser::Mailbox<'m>>) -> Vec<Mailbox> {
    let owned = |s: Option<&str>| s.unwrap_or_default().trim().to_owned();
    let mut out: Vec<Mailbox> = Vec::new();
    for m in run {
        let (mut name, address) = (owned(m.name()), owned(m.address()));
        // `Doe, Jane <j@x>` without quotes is one person, not two.
        if !name.is_empty() && !address.is_empty() {
            // Names have few commas. Without a limit, a list of thousands of
            // bare words would take quadratic time.
            for _ in 0..3 {
                let part = out.pop_if(|m| {
                    m.name.is_empty() != m.address.is_empty() && !m.address.contains('@')
                });
                let Some(m) = part else { break };
                name = format!("{}{}, {name}", m.name, m.address);
            }
        }
        out.push(Mailbox { name, address });
    }
    // Local mail comes from `root`, not from someone without an address. A name
    // can be decoded text with anything in it, so take only plain ones.
    let odd = |c: char| c.is_whitespace() || c.is_control() || (is_special(c) && c != '.');
    for m in &mut out {
        if m.address.is_empty() && !m.name.contains(odd) {
            std::mem::swap(&mut m.name, &mut m.address);
        }
    }
    out
}

/// The text of a text part, with a guess if it does not say how it is encoded.
pub fn part_text<'p>(part: &'p mail_parser::MessagePart) -> Option<Cow<'p, str>> {
    let known = || {
        let ct = part.content_type()?;
        encoding_rs::Encoding::for_label(ct.attribute("charset")?.as_bytes())
    };
    let text = part.text()?;
    if !text.contains('\u{fffd}') || known().is_some() {
        return Some(text);
    }
    let bytes = part.decoded();
    Some(Cow::Owned(
        String::from_utf8_lossy(&as_utf8(&bytes)).into_owned(),
    ))
}

/// The addresses in a header value.
pub fn address_list(value: &[u8]) -> Vec<Address> {
    let value = as_utf8(value);
    let parsed = HeaderForm::Addresses.parse(&value);
    let mut out = Vec::new();
    for (name, run) in parsed
        .value()
        .as_address()
        .into_iter()
        .flat_map(|list| list.groups())
    {
        let members = mailboxes(run);
        match name {
            Some(name) => out.push(Address::Group(name.trim().to_owned(), members)),
            None => out.extend(members.into_iter().map(Address::Mailbox)),
        }
    }
    out
}

/// The addresses in every field with this name.
pub fn address_header(fields: &Fields, name: &str) -> Vec<Address> {
    fields.all(name).flat_map(address_list).collect()
}

/// Takes the people out of their groups.
pub fn people(list: Vec<Address>) -> Vec<Mailbox> {
    list.into_iter()
        .flat_map(|a| match a {
            Address::Mailbox(m) => vec![m],
            Address::Group(_, members) => members,
        })
        .collect()
}

/// Sender name for display. Turns `Doe, Jane` around when the address agrees.
fn author(name: &str, address: &str) -> String {
    if name.is_empty() {
        return address.to_owned();
    }
    if let Some((last, first)) = name.split_once(',') {
        let (first, last) = (first.trim(), last.trim());
        let swapped = format!("{first} {last}");
        let user = address.split('@').next().unwrap_or_default().to_lowercase();
        if !first.is_empty() && !last.is_empty() && swapped.to_lowercase().replace(' ', ".") == user
        {
            return swapped;
        }
    }
    name.to_owned()
}

struct Walker<'a> {
    cfg: &'a IndexConfig,
    tok: &'a mut Tokenizer,
    doc: Doc,
}

impl Walker<'_> {
    fn add(&mut self, column: usize, text: &str) {
        let out = &mut self.doc.columns[column];
        self.tok.gap(out);
        self.tok.index(text, out);
    }

    fn message(&mut self, root: MessageRef<'_>) {
        let mut stack = vec![root];
        while let Some(message) = stack.pop() {
            for part in message.parts() {
                self.part(part, &mut stack);
            }
        }
    }

    fn part<'m>(&mut self, part: mail_parser::MessagePart<'m>, stack: &mut Vec<MessageRef<'m>>) {
        let mime = match part.content_type() {
            Some(ct) => {
                format!("{}/{}", ct.ctype(), ct.subtype().unwrap_or_default()).to_lowercase()
            }
            None => "text/plain".to_owned(),
        };
        self.add(MIMETYPE, &mime);
        self.doc.signed |= mime == "multipart/signed";
        self.doc.encrypted |= mime == "multipart/encrypted";
        // The signature of signed mail is not something the sender attached. A
        // forwarded message is text to search, whatever its disposition.
        let ours = (self.doc.signed && mime.ends_with("-signature"))
            || matches!(part.kind(), PartKind::Message(_));
        let attachment = !ours
            && part
                .content_disposition()
                .is_some_and(|d| d.is_attachment());
        if attachment {
            self.doc.attachment = true;
            if let Some(name) = part.attachment_name() {
                self.add(ATTACHMENT, name);
            }
            if !self.cfg.as_text.iter().any(|re| re.is_match(&mime)) {
                return;
            }
        }
        match part.kind() {
            PartKind::Message(inner) => stack.push(inner),
            PartKind::Html => {
                if let Some(html) = part_text(&part) {
                    self.add(BODY, &text::html_to_text(&html));
                }
            }
            PartKind::Text => {
                if let Some(t) = part_text(&part) {
                    self.add(BODY, &t);
                }
            }
            PartKind::Binary | PartKind::InlineBinary if attachment => {
                self.add(BODY, &String::from_utf8_lossy(&part.decoded()));
            }
            _ => {}
        }
    }
}

/// Every use of a message must parse it alike, so that part numbers agree.
pub fn parser() -> MessageParser {
    MessageParser::new()
        .max_depth(MAX_DEPTH)
        .max_parts(MAX_PARTS)
        .max_header_size(header::MAX_HEADER_BYTES)
}

/// Where the message starts, after an mbox `From ` line if there is one.
pub fn after_mbox_line(raw: &[u8]) -> usize {
    if raw.starts_with(b"From ") {
        raw.iter()
            .position(|&b| b == b'\n')
            .map_or(raw.len(), |n| n + 1)
    } else {
        0
    }
}

/// Parses a file. `None` means it is not mail (IDX-1, IDX-2).
pub fn parse(file: &[u8], cfg: &IndexConfig, tok: &mut Tokenizer) -> Option<Doc> {
    let raw = unzip(file)?;
    let raw = strip_mbox(&raw)?;
    let fields = Fields::read(raw).filter(Fields::is_mail)?;

    let mid = fields
        .first("Message-ID")
        .and_then(header::parse_message_id)
        .unwrap_or_else(|| header::file_id(file));
    let irt = fields.first("In-Reply-To").unwrap_or_default();
    let mut refs: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let references = fields
        .first("References")
        .map_or_default(header::parse_references);
    let last_ref = references.iter().rev().find(|r| **r != mid).cloned();
    let irt_ids = header::parse_references(irt);
    let parent = match irt_ids.first() {
        Some(id) if header::is_single_id(irt) && *id != mid => Some(id.clone()),
        _ => last_ref.or_else(|| irt_ids.iter().find(|r| **r != mid).cloned()),
    };
    for id in references.into_iter().chain(irt_ids) {
        if id != mid && seen.insert(id.clone()) {
            refs.push(id);
        }
    }

    let from = fields.first("From").unwrap_or_default();
    let subject = decode_text(fields.first("Subject").unwrap_or_default());
    let date = fields.first("Date").map(String::from_utf8_lossy);
    let mut w = Walker {
        cfg,
        tok,
        doc: Doc {
            legacy: header::legacy_id(&mid),
            mid,
            hash: header::file_hash(file),
            refs,
            parent,
            timestamp: date.and_then(|d| crate::date::parse(&d)).unwrap_or(0),
            from: decode_text(from),
            subject,
            ..Doc::default()
        },
    };

    let senders = people(address_list(from));
    w.doc.author = senders
        .first()
        .map_or_else(|| w.doc.from.clone(), |m| author(&m.name, &m.address));
    for Mailbox { name, address } in &senders {
        w.add(FROM, &format!("{name} {address}"));
    }
    for field in ["To", "Cc", "Bcc"] {
        for Mailbox { name, address } in people(address_header(&fields, field)) {
            w.add(TO, &format!("{name} {address}"));
        }
    }
    let subject = w.doc.subject.clone();
    w.add(SUBJECT, &subject);
    for (prefix, name) in &cfg.user_headers {
        for value in fields.all(name) {
            let out = &mut w.doc.columns[HEADER];
            w.tok.gap(out);
            w.tok.index_named(&decode_text(value), prefix, out);
        }
    }

    if let Some(message) = parser().parse(raw) {
        w.message(message.root());
    }
    Some(w.doc)
}

#[cfg(test)]
#[allow(clippy::format_collect, clippy::format_push_string)] // building test input
mod tests {
    use super::*;
    use crate::text::tests::assert_linear;

    fn try_doc(raw: &[u8]) -> Option<Doc> {
        parse(raw, &IndexConfig::default(), &mut Tokenizer::new())
    }
    fn doc(raw: &str) -> Doc {
        try_doc(raw.as_bytes()).expect("mail")
    }
    /// Unstemmed words of a column.
    fn col(d: &Doc, c: usize) -> String {
        d.columns[c]
            .split('\x1f')
            .filter(|t| !t.is_empty() && !t.starts_with('\x1e'))
            .map(|t| if t == "\x1d" { "|" } else { t })
            .collect::<Vec<_>>()
            .join(" ")
    }
    fn body(headers: &str, body: &str) -> String {
        col(&doc(&format!("From: a@x\n{headers}\n\n{body}")), BODY)
    }

    #[test]
    fn headers_and_identity() {
        let d = doc(
            "From: =?utf-8?q?Caf=C3=A9?= <a@x>\nTo: B <b@x>, c@x\nCc: D <d@x>\nSubject: =?utf-8?q?na=C3=AFve?=\n plan\nMessage-ID: <m@x>\nMessage-ID: <second@x>\nIn-Reply-To: <r2@x>\nReferences: <r1@x> <r1@x> <m@x>\nDate: Tue, 01 Dec 2026 10:00:00 +0100\n\nhi",
        );
        assert_eq!((d.mid.as_str(), d.timestamp), ("m@x", 1_796_115_600));
        assert_eq!(d.refs, ["r1@x", "r2@x"]);
        assert_eq!(d.parent.as_deref(), Some("r2@x"));
        assert_eq!(
            (d.subject.as_str(), d.author.as_str()),
            ("naïve plan", "Café")
        );
        assert_eq!(col(&d, TO), "b b x | c x | d d x");
        assert_eq!(d.legacy, None);
    }

    #[test]
    fn missing_values() {
        let d = doc("From: a@x\nDate: nonsense\n\nhi");
        assert_eq!((d.timestamp, d.parent, d.refs.len()), (0, None, 0));
        assert_eq!(d.mid, header::file_id(b"From: a@x\nDate: nonsense\n\nhi"));
    }

    #[test]
    fn parent_choice() {
        let p = |h: &str| doc(&format!("From: a@x\nMessage-ID: <m@x>\n{h}\n\n")).parent;
        assert_eq!(
            p("In-Reply-To: Your mail <b@x>\nReferences: <c@x> <d@x>").as_deref(),
            Some("d@x")
        );
        assert_eq!(p("In-Reply-To: Your mail <b@x>").as_deref(), Some("b@x"));
        assert_eq!(p("In-Reply-To: <m@x>\nReferences: <m@x>"), None);
    }

    #[test]
    fn not_mail() {
        for raw in [
            "",
            "just text\n",
            "Foo: bar\n\nx",
            "From x@y Tue Dec  1 10:00:00 2026\n",
        ] {
            assert_eq!(try_doc(raw.as_bytes()), None, "{raw:?}");
        }
    }

    #[test]
    fn mbox() {
        let one = "From x@y Tue Dec  1 10:00:00 2026\nFrom: x@y\nSubject: s\n\nhello\n\nFrom here on: prose\n";
        assert_eq!(col(&doc(one), BODY), "hello from here on prose");
        let two = format!("{one}\nFrom x@y Tue Dec  1 10:00:00 2026\nFrom: x@y\n\nbye\n");
        assert_eq!(try_doc(two.as_bytes()), None);
    }

    #[test]
    fn gzip() {
        use std::io::Write;
        let mut z = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        z.write_all(b"From: a@x\n\nzipped").unwrap();
        let z = z.finish().unwrap();
        assert_eq!(col(&try_doc(&z).unwrap(), BODY), "zipped");
        assert_eq!(try_doc(&z[..z.len() / 2]), None);
    }

    #[test]
    fn body_parts() {
        assert_eq!(body("Subject: s", "> quoted\n-- \nsig"), "quoted sig");
        assert_eq!(
            body("Content-Type: text/html", "<b class=\"no\">yes</b>"),
            "yes"
        );
        assert_eq!(body("Content-Type: application/pdf", "nope"), "");
        assert_eq!(
            body(
                "Content-Type: text/plain; charset=iso-8859-1\nContent-Transfer-Encoding: quoted-printable",
                "caf=E9 =93q=94"
            ),
            "café q"
        );
        assert_eq!(
            body("Content-Type: text/plain; charset=bogus", "still here"),
            "still here"
        );
    }

    #[test]
    fn multipart_table() {
        let d = doc(
            "From: a@x\nSubject: s\nContent-Type: multipart/mixed; boundary=B\n\n--B\nContent-Type: text/plain\n\nplain\n--B\nContent-Type: text/plain\nContent-Disposition: attachment; filename=\"n-1.txt\"\n\nhidden\n--B\nContent-Type: text/plain\nContent-Disposition: inline; filename=\"inl.txt\"\n\nshown\n--B\nContent-Type: message/rfc822\n\nFrom: i@x\nSubject: innersubj\n\ninner\n--B--\n",
        );
        assert_eq!(col(&d, BODY), "plain | shown | inner");
        assert_eq!(col(&d, ATTACHMENT), "n 1 txt");
        assert!(d.attachment && !d.signed && !d.encrypted);
        assert!(col(&d, MIMETYPE).contains("message rfc822"));
        assert_eq!(col(&d, SUBJECT), "s");
        let s = doc(
            "From: a@x\nContent-Type: multipart/signed; boundary=B\n\n--B\n\ntext\n--B\nContent-Type: application/pgp-signature\n\nSIG\n--B--\n",
        );
        assert_eq!((col(&s, BODY).as_str(), s.signed), ("text", true));
        assert!(
            doc("From: a@x\nContent-Type: multipart/encrypted; boundary=B\n\n--B--\n").encrypted
        );
    }

    #[test]
    fn attachment_as_text_and_user_header() {
        let cfg = IndexConfig {
            user_headers: vec![("List".into(), "List-Id".into())],
            as_text: vec![Regex::new("^application/x-diff$").unwrap()],
        };
        let raw = b"From: a@x\nList-Id: Dev <dev.x>\nContent-Type: application/x-diff\nContent-Disposition: attachment; filename=p\n\npatchy";
        let d = parse(raw, &cfg, &mut Tokenizer::new()).unwrap();
        assert_eq!(col(&d, BODY), "patchy");
        assert!(d.columns[HEADER].contains("\x1eList:dev\x1f"));
    }

    #[test]
    fn authors() {
        for (n, a, want) in [
            ("Doe, Jane", "jane.doe@x.com", "Jane Doe"),
            ("Doe, Jane", "jdoe@x.com", "Doe, Jane"),
            ("", "q@x", "q@x"),
        ] {
            assert_eq!(author(n, a), want);
        }
        assert_eq!(doc("From: q@x (Name)\n\n").author, "Name");
    }

    #[test]
    fn hostile_input_is_bounded() {
        let mut raw = String::from("From: a@x\n");
        for i in 0..10_000 {
            raw += &format!("Content-Type: multipart/mixed; boundary=b{i}\n\n--b{i}\n");
        }
        raw += "\ndeep";
        let t = std::time::Instant::now();
        doc(&raw);
        doc(&format!(
            "From: a@x\nSubject: {}\nReferences: {}\n\n",
            "(".repeat(100_000),
            "(".repeat(100_000)
        ));
        doc(&format!(
            "From: a@x\nContent-Type: text/html\n\n{}",
            "<a \"".repeat(50_000)
        ));
        doc(&format!(
            "From: a@x\nContent-Type: text/html\n\n{}",
            "<script>x</".repeat(50_000)
        ));
        assert!(t.elapsed().as_secs() < 5, "{:?}", t.elapsed());
        doc("From: a@x\nContent-Type: multipart/mixed\nContent-Transfer-Encoding: base64\n\n!!!");
    }

    #[test]
    fn mbox_scan_is_linear() {
        assert_linear("separators", 5_000, |n| {
            let raw = format!("From x\nSubject: s\n\n{}", " \nFrom x\nA: b\n".repeat(n));
            assert!(try_doc(raw.as_bytes()).is_some());
        });
    }

    #[test]
    fn header_block_is_bounded() {
        let ids: String = (0..300_000).map(|i| format!("<{i}@x>\n ")).collect();
        let d = doc(&format!(
            "From: a@x\nIn-Reply-To: <p@x>\nReferences: {ids}\nSubject: late\n\nhi"
        ));
        assert!(
            d.refs.len() <= header::MAX_REFERENCES + 1,
            "{}",
            d.refs.len()
        );
        assert_eq!(d.parent.as_deref(), Some("p@x"));
        assert_eq!(col(&d, BODY), "hi");
    }

    #[test]
    fn folded_text_keeps_its_blanks() {
        for (raw, want) in [
            ("Fold\n  two", "Fold  two"),
            ("Tab\r\n\tx  y", "Tab\tx  y"),
            ("=?utf-8?q?a?=\n =?utf-8?q?b?=  c", "ab  c"),
            ("end \n  ", "end"),
        ] {
            assert_eq!(decode_text(raw.as_bytes()), want, "{raw:?}");
        }
    }

    #[test]
    fn author_names_as_observed() {
        for (from, want) in [
            ("\"Doe, Jane\" <Jane.Doe@x>", "Jane Doe"),
            ("\"Doe, Jane A\" <jane.a.doe@x>", "Jane A Doe"),
            ("\"Doe, Jane\" <jane_doe@x>", "Doe, Jane"),
            ("\"Doe, Jane\" <doe.jane@x>", "Doe, Jane"),
            ("Doe, Jane <jane.doe@x>", "Jane Doe"),
            ("Doe, Jane <jdoe@x>", "Doe, Jane"),
            (
                "Williams III, Bill </O=ENRON/CN=BWILLIA5>",
                "Williams III, Bill",
            ),
            ("A <a@x>, B <b@x>", "A"),
            ("a@x, B <b@x>", "a@x"),
        ] {
            let d = parse(
                format!("From: {from}\nSubject: s\n\nx").as_bytes(),
                &IndexConfig::default(),
                &mut Tokenizer::new(),
            );
            assert_eq!(d.unwrap().author, want, "{from}");
        }
    }

    #[test]
    fn a_signature_is_not_an_attachment() {
        let mail = |outer: &str| {
            let raw = format!(
                "From: a@x\nContent-Type: multipart/{outer}; boundary=B\n\n--B\n\nhi\n--B\nContent-Type: application/pgp-signature\nContent-Disposition: attachment; filename=signature.asc\n\nsig\n--B--\n"
            );
            let d = parse(
                raw.as_bytes(),
                &IndexConfig::default(),
                &mut Tokenizer::new(),
            )
            .unwrap();
            (d.signed, d.attachment)
        };
        assert_eq!(mail("signed"), (true, false));
        assert_eq!(mail("mixed"), (false, true));
    }

    #[test]
    fn address_list_is_linear() {
        assert_linear("names", 10_000, |n| {
            let raw = format!("From: {} <a@x>\nSubject: s\n\nx", "word, ".repeat(n));
            assert!(try_doc(raw.as_bytes()).is_some());
        });
    }

    #[test]
    fn a_forwarded_message_is_searched_even_as_attachment() {
        let raw = "From: a@x\nContent-Type: multipart/mixed; boundary=B\n\n--B\n\nhi\n--B\nContent-Type: message/rfc822\nContent-Disposition: attachment; filename=f.eml\n\nFrom: i@x\nSubject: s\nContent-Type: multipart/mixed; boundary=C\n\n--C\n\ninnertext\n--C\nContent-Type: application/pdf\nContent-Disposition: attachment; filename=inner.pdf\n\nx\n--C--\n--B--\n";
        let with = |raw: &str| {
            let d = parse(
                raw.as_bytes(),
                &IndexConfig::default(),
                &mut Tokenizer::new(),
            )
            .unwrap();
            assert!(d.columns[BODY].contains("innertext"));
            d.attachment
        };
        assert!(with(raw), "the inner message has an attachment");
        assert!(!with(&raw.replace(
            "Disposition: attachment; filename=inner.pdf",
            "Disposition: inline"
        )));
    }

    #[test]
    fn dates_as_people_write_them() {
        const T: i64 = 1_796_119_200; // 2026-12-01 10:00:00 UTC
        let date = |d: &str| doc(&format!("From: a@x\nDate: {d}\n\nx")).timestamp;
        for d in [
            "Tue, 01 Dec 2026 10:00:00 +0000",
            "Tue, 01 Dec 2026 11:00:00 +0100",
            "Tue, 1 Dec 2026 10:00 GMT",
            "Tue, 01 Dec 2026 05:00:00 EST",
            "Tue, 01 Dec 2026 10:00:00 +0000 (UTC)",
            "Tue, 01 Dec 2026 10:00:00",
            "Tue Dec  1 10:00:00 2026",
            "Tue Dec  1 10:00:00 UTC 2026",
            "Tue Dec  1 11:00:00 2026 +0100",
            "01 December 2026 10:00:00",
            "Tuesday, 01-Dec-2026 10:00:00 GMT",
            "01-Dec-26 10:00:00 +0000",
            "Tue, 01 Dec 0026 10:00:00 +0000",
            "2026-12-01 10:00:00",
            "2026-12-01T10:00:00Z",
            "2026-12-01T12:00:00+02:00",
            "12/01/2026 10:00",
            "Dec 1, 2026 10:00:00 AM",
        ] {
            assert_eq!(date(d), T, "{d}");
        }
        assert_eq!(date("Dec 1, 2026 10:00:00 PM"), T + 43_200);
        for d in [
            "",
            "nonsense",
            "32 Dec 2026 10:00:00 +0000",
            "1 Dec 2026 25:00:00 +0000",
            "31 Feb 2026 10:00:00",
        ] {
            assert_eq!(date(d), 0, "{d}");
        }
    }

    #[test]
    fn asian_charsets() {
        for (charset, bytes, want) in [
            ("gb2312", &b"\xd6\xd0\xce\xc4"[..], "中文"),
            ("gb18030", b"\xd6\xd0\xce\xc4", "中文"),
            ("big5", b"\xa4\xa4\xa4\xe5", "中文"),
            ("euc-kr", b"\xc7\xd1\xb1\xb9", "한국"),
            ("shift_jis", b"\x93\xfa\x96\x7b", "日本"),
            ("euc-jp", b"\xc6\xfc\xcb\xdc", "日本"),
            ("iso-2022-jp", b"\x1b$BF|K\\\x1b(B", "日本"),
        ] {
            let head = format!("From: a@x\nContent-Type: text/plain; charset={charset}\n\n");
            let d = try_doc(&[head.as_bytes(), bytes].concat()).unwrap();
            assert_eq!(col(&d, BODY), want, "{charset}");
        }
        assert_eq!(doc("Subject: =?gb2312?B?1tDOxNfW?=\n\n").subject, "中文字");
    }

    #[test]
    fn unencoded_headers() {
        let d = try_doc(b"From: Ren\xe9 <r@x>\nSubject: raw caf\xe9 subj\n\nx").unwrap();
        assert_eq!(
            (d.subject.as_str(), d.author.as_str()),
            ("raw café subj", "René")
        );
        assert_eq!(col(&d, FROM), "rené r x");
        assert_eq!(doc("Subject: utf café\n\n").subject, "utf café");
    }
}

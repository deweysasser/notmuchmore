//! Shows one mail file as structured data or text (§11.4, §16).

use crate::date;
use crate::emit::Value;
use crate::error::{Error, IoContext, Result};
use crate::header::{self, Fields};
use crate::message::{self, Address};
use jiff::tz::{Offset, TimeZone};
use jiff::{Timestamp, ZonedDateTime};
use mail_parser::{HeaderName, MessagePart, PartKind};
use std::borrow::Cow;
use std::io::Write;
use std::path::Path;

/// What to include of a message's body.
#[derive(Debug, Clone, Copy)]
pub struct Body {
    pub html: bool,
}

/// One mail file, ready to be shown.
pub struct Mail {
    /// As it is on disk, but unzipped.
    file: Vec<u8>,
    /// Where the message starts, after an mbox `From ` line.
    start: usize,
    parsed: mail_parser::Message<'static>,
}

/// A part with its number, and what it holds.
struct Part<'m> {
    id: usize,
    part: MessagePart<'m>,
}

/// Text from a message, made safe to stand within one line.
pub fn one_line(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() && c != '\t' { ' ' } else { c })
        .collect()
}

/// The parts directly inside this one.
fn inside(part: MessagePart<'_>) -> Vec<MessagePart<'_>> {
    match part.kind() {
        PartKind::Message(m) => vec![m.root_part()],
        _ => part.children().collect(),
    }
}

fn unix_lines(text: Cow<'_, str>) -> String {
    if text.contains("\r\n") {
        text.replace("\r\n", "\n")
    } else {
        text.into_owned()
    }
}

/// The time of a `Date` header, in the zone it was written in.
pub fn date_of(fields: &Fields) -> ZonedDateTime {
    let zero = || ZonedDateTime::new(Timestamp::UNIX_EPOCH, TimeZone::UTC);
    let parse = || {
        let text = String::from_utf8_lossy(fields.first("Date")?);
        let (seconds, zone) = date::parse_zoned(&text)?;
        let zone = Offset::from_seconds(i32::try_from(zone * 60).ok()?).ok()?;
        let t = Timestamp::from_second(seconds).ok()?;
        Some(ZonedDateTime::new(t, TimeZone::fixed(zone)))
    };
    parse().unwrap_or_else(zero)
}

pub fn rfc_date(t: &ZonedDateTime) -> String {
    t.strftime("%a, %d %b %Y %H:%M:%S %z").to_string()
}

/// Writes addresses the way they appear in a header.
pub fn address_list(list: &[Address]) -> String {
    let list: Vec<String> = list.iter().map(ToString::to_string).collect();
    list.join(", ")
}

/// Headers as shown: decoded, and with the addresses written alike.
fn headers(fields: &Fields, extra: &[String]) -> Vec<(String, String)> {
    let mut out = vec![
        ("Subject".to_owned(), text_header(fields, "Subject")),
        ("From".to_owned(), text_header(fields, "From")),
    ];
    for name in ["To", "Cc", "Bcc", "Reply-To"] {
        let list = address_list(&message::address_header(fields, name));
        if !list.is_empty() {
            out.push((name.to_owned(), list));
        }
    }
    out.push(("Date".to_owned(), rfc_date(&date_of(fields))));
    for name in extra {
        let known = out.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
        if let (false, Some((name, v))) = (known, fields.named(name)) {
            out.push((name, message::decode_text(v)));
        }
    }
    out
}

pub fn text_header(fields: &Fields, name: &str) -> String {
    message::decode_text(fields.first(name).unwrap_or_default())
}

fn headers_value(fields: &Fields, extra: &[String]) -> Value {
    Value::Map(
        headers(fields, extra)
            .into_iter()
            .map(|(k, v)| (k.into(), Value::Str(v)))
            .collect(),
    )
}

fn headers_text(fields: &Fields, out: &mut dyn Write) -> Result<()> {
    for (name, value) in headers(fields, &[]) {
        if name != "Bcc" && name != "Reply-To" {
            writeln!(out, "{name}: {}", one_line(&value))?;
        }
    }
    Ok(())
}

/// A `Content-*` value without its parameters, in the case it was written in.
/// The parser gives it in lower case.
fn as_written(part: &MessagePart, name: HeaderName, parsed: String) -> String {
    let raw = part.headers().get(name).map(|h| h.raw_value());
    let raw = String::from_utf8_lossy(raw.unwrap_or_default());
    match raw.split(';').next().unwrap_or_default().trim() {
        r if r.eq_ignore_ascii_case(&parsed) => r.to_owned(),
        _ => parsed,
    }
}

/// Whether this says it is a container, but has no boundary. It is shown as
/// text, or what it holds would never be seen.
fn is_broken_container(part: &MessagePart) -> bool {
    !part.is_multipart()
        && part
            .content_type()
            .is_some_and(|c| c.ctype().eq_ignore_ascii_case("multipart"))
}

/// The text to show for a part, with Unix line ends.
fn shown_text(part: &MessagePart, body: Body) -> Option<String> {
    let text = match part.kind() {
        PartKind::Html if !body.html => return None,
        PartKind::Text | PartKind::Html => message::part_text(part)?,
        _ if is_broken_container(part) => {
            String::from_utf8_lossy(&part.decoded()).into_owned().into()
        }
        _ => return None,
    };
    Some(unix_lines(text))
}

fn content_type(part: &MessagePart) -> String {
    match part.content_type() {
        Some(_) if is_broken_container(part) => "text/plain".to_owned(),
        Some(c) => as_written(
            part,
            HeaderName::ContentType,
            format!("{}/{}", c.ctype(), c.subtype().unwrap_or("plain")),
        ),
        None => "text/plain".to_owned(),
    }
}

/// The headers of the message inside a `message/rfc822` part.
fn inner_fields<'m>(root: &MessagePart<'m>) -> Option<Fields<'m>> {
    Fields::read(root.raw_headers())
}

impl Mail {
    pub fn open(path: &Path) -> Result<Self> {
        Self::new(&std::fs::read(path).at(path)?)
            .ok_or_else(|| Error::msg(format!("{} is not mail", path.display())))
    }

    pub fn new(file: &[u8]) -> Option<Self> {
        let file = message::unzip(file)?.into_owned();
        let start = message::after_mbox_line(&file);
        let parsed = message::parser().parse(&file[start..])?.into_owned();
        Some(Mail {
            file,
            start,
            parsed,
        })
    }

    /// The message without an mbox `From ` line.
    pub fn raw(&self) -> &[u8] {
        &self.file[self.start..]
    }

    /// The file, unzipped but otherwise as it is.
    pub fn file(&self) -> &[u8] {
        &self.file
    }

    pub fn fields(&self) -> Fields<'_> {
        Fields::read(self.raw()).unwrap_or_default()
    }

    fn root(&self) -> Part<'_> {
        Part {
            id: 1,
            part: self.parsed.root().root_part(),
        }
    }

    /// Parts count from 1, each before those inside it (SHW-3).
    fn part(&self, wanted: usize) -> Option<Part<'_>> {
        let mut stack = vec![self.root().part];
        let mut id = 0;
        while let Some(part) = stack.pop() {
            id += 1;
            if id == wanted {
                return Some(Part { id, part });
            }
            stack.extend(inside(part).into_iter().rev());
        }
        None
    }

    pub fn headers_value(&self, extra: &[String]) -> Value {
        headers_value(&self.fields(), extra)
    }

    pub fn body_value(&self, body: Body) -> Value {
        let mut next = 1;
        Value::List(vec![value(self.root().part, &mut next, body)])
    }

    /// Part `n` as structured data.
    pub fn part_value(&self, n: usize, body: Body) -> Option<Value> {
        let Part { mut id, part } = self.part(n)?;
        Some(value(part, &mut id, body))
    }

    pub fn headers_text(&self, out: &mut dyn Write) -> Result<()> {
        headers_text(&self.fields(), out)
    }

    pub fn body_text(&self, body: Body, out: &mut dyn Write) -> Result<()> {
        writeln!(out, "\x0cbody{{")?;
        text(self.root().part, &mut 1, body, out)?;
        writeln!(out, "\x0cbody}}")?;
        Ok(())
    }

    /// Part `n` as text. False if there is none.
    pub fn part_text(&self, n: usize, body: Body, out: &mut dyn Write) -> Result<bool> {
        let Some(Part { mut id, part }) = self.part(n) else {
            return Ok(false);
        };
        text(part, &mut id, body, out)?;
        Ok(true)
    }

    /// The bytes of part `n`: decoded for a leaf, as they are for others
    /// (SHW-4).
    pub fn part_raw(&self, n: usize) -> Option<Cow<'_, [u8]>> {
        let part = self.part(n)?.part;
        Some(match part.kind() {
            PartKind::Message(m) => match part.encoding() {
                mail_parser::Encoding::None => Cow::Borrowed(part.raw_body()),
                _ => Cow::Owned(m.root_part().raw().to_vec()),
            },
            PartKind::Multipart if part.parent().is_none() => {
                // The other headers belong to the message, not to its body.
                let mut out = header::content_fields(part.raw_headers());
                out.push(b'\n');
                out.extend_from_slice(part.raw_body());
                Cow::Owned(out)
            }
            PartKind::Multipart => Cow::Borrowed(part.raw()),
            _ => part.decoded(),
        })
    }

    /// Readable text of the body, for quoting in a reply.
    pub fn leaves(&self) -> Vec<Leaf> {
        let mut out = Vec::new();
        let mut stack = vec![self.root().part];
        while let Some(part) = stack.pop() {
            if let PartKind::Message(m) = part.kind() {
                let fields = inner_fields(&m.root_part()).unwrap_or_default();
                out.push(Leaf::Headers(headers(&fields, &[])));
            }
            if part.is_multipart() || part.is_message() {
                stack.extend(inside(part).into_iter().rev());
                continue;
            }
            if content_type(&part).to_lowercase().ends_with("-signature") {
                continue;
            }
            let attachment = part
                .content_disposition()
                .is_some_and(|d| d.is_attachment());
            out.push(match part.kind() {
                PartKind::Text if !attachment => {
                    Leaf::Text(unix_lines(message::part_text(&part).unwrap_or_default()))
                }
                _ if attachment => Leaf::Attachment(
                    part.attachment_name().map_or_default(one_line),
                    content_type(&part),
                ),
                _ => Leaf::Other(content_type(&part)),
            });
        }
        out
    }
}

/// What a reply quotes, or mentions.
#[derive(Debug, PartialEq)]
pub enum Leaf {
    Text(String),
    /// Of a message inside this one, by name.
    Headers(Vec<(String, String)>),
    /// Its name and type.
    Attachment(String, String),
    /// The type of something that is not text.
    Other(String),
}

/// Structured data for a part. `next` is its number, and afterwards the number
/// of the part that follows. The parser limits how deep parts can nest.
fn value(part: MessagePart, next: &mut usize, body: Body) -> Value {
    let mut out = vec![("id".into(), Value::Int(*next as i64))];
    *next += 1;
    let mut add = |key: &'static str, v: Value| out.push((key.into(), v));
    add("content-type", Value::Str(content_type(&part)));
    if let Some(d) = part.content_disposition() {
        let d = as_written(&part, HeaderName::ContentDisposition, d.ctype().to_owned());
        add("content-disposition", Value::Str(d));
    }
    if let Some(id) = part.content_id() {
        add("content-id", id.into());
    }
    if let Some(name) = part.attachment_name() {
        add("filename", name.into());
    }
    match part.kind() {
        PartKind::Multipart => {
            let parts = part.children().map(|p| value(p, next, body)).collect();
            add("content", Value::List(parts));
        }
        PartKind::Message(m) => {
            let root = m.root_part();
            let fields = inner_fields(&root).unwrap_or_default();
            let inner = Value::Map(vec![
                ("headers".into(), headers_value(&fields, &[])),
                ("body".into(), Value::List(vec![value(root, next, body)])),
            ]);
            add("content", Value::List(vec![inner]));
        }
        _ => {
            if let Some(text) = shown_text(&part, body) {
                add("content", Value::Str(text));
            } else {
                if let Some(c) = part.content_type().and_then(|c| c.attribute("charset")) {
                    add("content-charset", c.into());
                }
                if let Some(e) = part.content_transfer_encoding() {
                    add("content-transfer-encoding", e.into());
                }
                let length = part.raw_body().len();
                add("content-length", Value::Int(length as i64));
            }
        }
    }
    Value::Map(out)
}

fn text(part: MessagePart, next: &mut usize, body: Body, out: &mut dyn Write) -> Result<()> {
    let attached = part
        .content_disposition()
        .is_some_and(|d| d.is_attachment());
    let kind = if attached { "attachment" } else { "part" };
    let mime = one_line(&content_type(&part));
    write!(out, "\x0c{kind}{{ ID: {next}")?;
    *next += 1;
    if let Some(name) = part.attachment_name() {
        write!(out, ", Filename: {}", one_line(name))?;
    }
    if let Some(id) = part.content_id() {
        write!(out, ", Content-id: {}", one_line(id))?;
    }
    writeln!(out, ", Content-type: {mime}")?;
    match part.kind() {
        PartKind::Multipart => {
            for p in part.children() {
                text(p, next, body, out)?;
            }
        }
        PartKind::Message(m) => {
            let root = m.root_part();
            writeln!(out, "\x0cheader{{")?;
            headers_text(&inner_fields(&root).unwrap_or_default(), out)?;
            writeln!(out, "\x0cheader}}\n\x0cbody{{")?;
            text(root, next, body, out)?;
            writeln!(out, "\x0cbody}}")?;
        }
        _ => match shown_text(&part, body) {
            Some(text) => write!(out, "{text}")?,
            None => writeln!(out, "Non-text part: {mime}")?,
        },
    }
    writeln!(out, "\x0c{kind}}}")?;
    Ok(())
}

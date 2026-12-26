//! `reply`: a template to answer a message with (§11.10).

use crate::emit::{self, Format, Value};
use crate::error::Result;
use crate::header::{self, Fields};
use crate::message::{self, Mailbox, address_header, people};
use crate::render::{Leaf, Mail, one_line, text_header};
use crate::search::{Search, Window};
use crate::show::{Item, Shower};
use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Default,
    HeadersOnly,
    Structured(Format),
}

/// Who is answering.
#[derive(Debug, Clone, Default)]
pub struct User {
    pub name: String,
    /// The primary address first.
    pub addresses: Vec<String>,
}

impl User {
    fn owns(&self, m: &Mailbox) -> bool {
        self.addresses
            .iter()
            .any(|a| a.eq_ignore_ascii_case(&m.address))
    }

    /// The address of ours that a message was sent to (RPL-4).
    fn address_in(&self, fields: &Fields) -> String {
        for name in [
            "From",
            "To",
            "Cc",
            "Bcc",
            "Envelope-To",
            "X-Original-To",
            "Delivered-To",
        ] {
            let list = people(address_header(fields, name));
            if let Some(m) = list.into_iter().find(|m| self.owns(m)) {
                return m.address;
            }
        }
        for line in fields.all("Received") {
            let line = String::from_utf8_lossy(line).to_ascii_lowercase();
            let end = |c: char| c.is_whitespace() || "<>(),;:\"'".contains(c);
            let has = |a: &&String| line.split(end).any(|w| w == a.to_ascii_lowercase());
            if let Some(a) = self.addresses.iter().find(has) {
                return a.clone();
            }
        }
        // `by mx.example.org` is a host of ours if we have an address there.
        for line in fields.all("Received") {
            let line = String::from_utf8_lossy(line).to_ascii_lowercase();
            let mut words = line.split_whitespace();
            let Some(host) = words.find(|w| *w == "by").and_then(|_| words.next()) else {
                continue;
            };
            let host = host.trim_end_matches(['.', ';']);
            let serves = |a: &&String| {
                let domain = a
                    .rsplit('@')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let before = host.strip_suffix(domain.as_str());
                !domain.is_empty() && before.is_some_and(|b| b.is_empty() || b.ends_with('.'))
            };
            if let Some(a) = self.addresses.iter().find(serves) {
                return a.clone();
            }
        }
        self.addresses.first().cloned().unwrap_or_default()
    }
}

#[derive(Debug, Default, PartialEq)]
struct Headers {
    subject: String,
    from: Vec<Mailbox>,
    to: Vec<Mailbox>,
    cc: Vec<Mailbox>,
    bcc: Vec<Mailbox>,
    in_reply_to: String,
    references: String,
}

/// Whether this can stand in a header without turning into something else, such
/// as two addresses. Only a quoted local part may hold special characters.
fn is_one_address(address: &str) -> bool {
    let rest = match address.strip_prefix('"') {
        None => address,
        Some(quoted) => {
            let mut escaped = false;
            let end = quoted.find(|c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            });
            match end.map(|n| &quoted[n + 1..]) {
                Some(domain) if domain.len() > 1 && domain.starts_with('@') => domain,
                _ => return false,
            }
        }
    };
    let odd = |c: char| c.is_whitespace() || c.is_control() || ",;<>\"\\".contains(c);
    !address.contains(char::is_control) && !rest.is_empty() && !rest.contains(odd)
}

/// Whom to answer (RPL-1 to RPL-3), as To, Cc and Bcc.
fn recipients(fields: &Fields, user: &User, all: bool) -> [Vec<Mailbox>; 3] {
    let get = |name| people(address_header(fields, name));
    let (from, reply_to) = (get("From"), get("Reply-To"));
    let lists = [get("To"), get("Cc"), get("Bcc")];
    let known: HashSet<String> = lists[..2]
        .iter()
        .flatten()
        .map(|m| m.address.to_lowercase())
        .collect();
    let listed = |m: &Mailbox| known.contains(&m.address.to_lowercase());
    // Some mailing lists set Reply-To to themselves. Then an answer to the
    // sender alone would go to everyone.
    let sender = if reply_to.iter().all(listed) {
        from
    } else {
        reply_to
    };
    let mut seen: HashSet<String> = HashSet::new();
    let mut others = |list: Vec<Mailbox>| -> Vec<Mailbox> {
        list.into_iter()
            .filter(|m| {
                let address = m.address.to_lowercase();
                is_one_address(&address) && !user.owns(m) && seen.insert(address)
            })
            .collect()
    };
    let sender = others(sender);
    let [to, cc, bcc] = lists.map(&mut others);
    if all {
        return [sender.into_iter().chain(to).collect(), cc, bcc];
    }
    // To our own mail: whoever got it, in the same place, or a Bcc would show.
    let none = Vec::new;
    if !sender.is_empty() || !to.is_empty() {
        [if sender.is_empty() { to } else { sender }, none(), none()]
    } else if !cc.is_empty() {
        [none(), cc, none()]
    } else {
        [none(), none(), bcc]
    }
}

fn headers(mail: &Mail, mid: &str, user: &User, all: bool) -> Headers {
    let fields = mail.fields();
    let subject = one_line(&text_header(&fields, "Subject"));
    let has_re = subject
        .get(..3)
        .is_some_and(|s| s.eq_ignore_ascii_case("re:"));
    let [to, cc, bcc] = recipients(&fields, user, all);
    let mut ids = header::parse_references(fields.first("References").unwrap_or_default());
    if ids.is_empty() {
        ids = header::parse_references(fields.first("In-Reply-To").unwrap_or_default());
        ids.truncate(1);
    }
    ids.retain(|id| id != mid);
    ids.push(mid.to_owned());
    let ids: Vec<String> = ids.iter().map(|id| one_line(&format!("<{id}>"))).collect();
    Headers {
        subject: if has_re {
            subject
        } else {
            format!("Re: {subject}")
        },
        from: vec![Mailbox {
            name: user.name.clone(),
            address: user.address_in(&fields),
        }],
        to,
        cc,
        bcc,
        in_reply_to: ids[ids.len() - 1].clone(),
        references: ids.join(" "),
    }
}

fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for three in data.chunks(3) {
        let n = (0..3).fold(0usize, |n, i| {
            n << 8 | usize::from(three.get(i).copied().unwrap_or(0))
        });
        for i in 0..4 {
            out.push(match i <= three.len() {
                true => char::from(DIGITS[n >> (18 - 6 * i) & 63]),
                false => '=',
            });
        }
    }
    out
}

/// Encodes text for a header (RFC 2047), but only the words that need it.
fn encoded(text: &str) -> String {
    encoded_if(text, |w| !w.is_ascii())
}

/// Encodes from the first to the last word that `needs` it.
fn encoded_if(text: &str, needs: impl Fn(&str) -> bool) -> String {
    let words: Vec<&str> = text.split(' ').collect();
    let (Some(first), Some(last)) = (
        words.iter().position(|w| needs(w)),
        words.iter().rposition(|w| needs(w)),
    ) else {
        return text.to_owned();
    };
    let mut out: Vec<String> = words[..first].iter().map(|w| (*w).to_owned()).collect();
    // An encoded word has at most 75 characters, and whole characters only.
    let mut chunk = String::new();
    let mut close = |chunk: &mut String| {
        out.push(format!("=?utf-8?B?{}?=", base64(chunk.as_bytes())));
        chunk.clear();
    };
    for c in words[first..=last].join(" ").chars() {
        if chunk.len() + c.len_utf8() > 45 {
            close(&mut chunk);
        }
        chunk.push(c);
    }
    close(&mut chunk);
    out.extend(words[last + 1..].iter().map(|w| (*w).to_owned()));
    out.join(" ")
}

fn encoded_list(list: &[Mailbox]) -> String {
    let one = |m: &Mailbox| match m.name.is_ascii() {
        true => m.to_string(),
        // A comma left as it is would start another recipient.
        false => {
            let needs = |w: &str| !w.is_ascii() || w.contains(message::is_special);
            format!("{} <{}>", encoded_if(&m.name, needs), m.address)
        }
    };
    one_line(&list.iter().map(one).collect::<Vec<_>>().join(", "))
}

fn list(list: &[Mailbox]) -> String {
    let list: Vec<String> = list.iter().map(Mailbox::to_string).collect();
    one_line(&list.join(", "))
}

/// Writes a header, on several lines if it is long.
fn folded(name: &str, value: &str) -> String {
    let mut out = format!("{name}:");
    let mut width = out.len();
    for word in value.split(' ') {
        // Only the first word must stay on the line of the name.
        if width + 1 + word.len() > 78 && width > name.len() + 1 && !word.is_empty() {
            out.push('\n');
            width = 0;
        }
        // Lists continue with a tab, as notmuch writes them. In a subject that
        // would change the text.
        out.push(if width == 0 && name != "Subject" {
            '\t'
        } else {
            ' '
        });
        out.push_str(word);
        width += 1 + word.len();
    }
    out.push('\n');
    out
}

fn quoted(text: &str, out: &mut String) {
    for line in text.lines() {
        let _ = writeln!(out, "> {line}");
    }
}

fn body(mail: &Mail) -> String {
    let fields = mail.fields();
    let from = one_line(&text_header(&fields, "From"));
    let mut out = String::new();
    let _ = match fields.first("Date") {
        // As the sender wrote it, even if it makes no sense.
        Some(date) => writeln!(
            out,
            "On {}, {from} wrote:",
            one_line(&String::from_utf8_lossy(date)).trim()
        ),
        None => writeln!(out, "{from} wrote:"),
    };
    for leaf in mail.leaves() {
        match leaf {
            Leaf::Text(t) => quoted(&t, &mut out),
            Leaf::Headers(list) => {
                for name in ["From", "To", "Cc", "Subject", "Date"] {
                    if let Some((_, v)) = list.iter().find(|(n, v)| n == name && !v.is_empty()) {
                        quoted(&format!("{name}: {}", one_line(v)), &mut out);
                    }
                }
                out.push_str(">\n");
            }
            Leaf::Attachment(name, mime) => {
                let _ = writeln!(out, "Attachment: {name} ({mime})");
            }
            Leaf::Other(mime) => {
                let _ = writeln!(out, "Non-text part: {mime}");
            }
        }
    }
    out
}

impl Headers {
    fn value(&self) -> Value {
        let mut out = vec![
            ("Subject", self.subject.clone()),
            ("From", list(&self.from)),
            ("To", list(&self.to)),
            ("Cc", list(&self.cc)),
            ("Bcc", list(&self.bcc)),
            ("In-reply-to", self.in_reply_to.clone()),
            ("References", self.references.clone()),
        ];
        out.retain(|(k, v)| !v.is_empty() || matches!(*k, "Subject" | "From"));
        Value::Map(
            out.into_iter()
                .map(|(k, v)| (k.into(), Value::Str(v)))
                .collect(),
        )
    }

    fn text(&self, all: bool) -> String {
        let mut out = String::new();
        let mut add = |name: &str, value: String| {
            if !value.is_empty() {
                out.push_str(&folded(name, &value));
            }
        };
        if all {
            add("From", encoded_list(&self.from));
            add("Subject", encoded(&self.subject));
            add("To", encoded_list(&self.to));
            add("Cc", encoded_list(&self.cc));
            add("In-Reply-To", self.in_reply_to.clone());
            add("References", self.references.clone());
            add("Bcc", encoded_list(&self.bcc));
        } else {
            add("In-Reply-To", self.in_reply_to.clone());
            add("References", self.references.clone());
            add("To", encoded_list(&self.to));
            add("Cc", encoded_list(&self.cc));
            add("Bcc", encoded_list(&self.bcc));
        }
        out.push('\n');
        out
    }
}

/// Writes templates for the matches, or for the only one if it is structured.
pub fn reply(
    shower: &Shower,
    search: &Search,
    user: &User,
    style: Style,
    all: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let one = |item: Item, out: &mut dyn Write| -> Result<()> {
        let mail = shower.open(&item)?;
        let h = headers(&mail, item.mid(), user, all);
        match style {
            Style::Default => write!(out, "{}{}", h.text(true), body(&mail))?,
            Style::HeadersOnly => write!(out, "{}", h.text(false))?,
            Style::Structured(f) => {
                let value = Value::Map(vec![
                    ("reply-headers".into(), h.value()),
                    ("original".into(), shower.value(&item)?),
                ]);
                emit::write(&value, f, out)?;
                writeln!(out)?;
            }
        }
        Ok(())
    };
    if let Style::Structured(_) = style {
        return one(shower.single(search)?.unmatched(), out);
    }
    search.messages(Window::default(), |id, mid| one(Item::new(id, mid), out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> User {
        User {
            name: "Me".into(),
            addresses: vec!["me@x".into(), "alias@x".into()],
        }
    }

    fn made(mail: &str, all: bool) -> String {
        let mail = Mail::new(mail.as_bytes()).unwrap();
        headers(&mail, "id@x", &user(), all).text(false)
    }

    #[test]
    fn everyone_gets_one_copy() {
        let mail = "From: A <a@x>\nTo: ME@x, b@x, Bob <B@x>, a@x\nCc: b@x, c@x\nBcc: d@x\n\n";
        assert_eq!(
            made(mail, true),
            "In-Reply-To: <id@x>\nReferences: <id@x>\nTo: A <a@x>, b@x\nCc: c@x\nBcc: d@x\n\n"
        );
        assert!(made(mail, false).ends_with("\nTo: A <a@x>\n\n"));
        assert!(made("From: root\nTo: bob, c@x\n\n", true).contains("\nTo: root, bob, c@x\n"));
        assert!(!made("From: <a@x, evil@bad>\nTo: b@x\n\n", true).contains("evil"));
    }

    #[test]
    fn a_list_that_answers_to_itself_is_ignored() {
        let to = |mail: &str| made(mail, false).lines().nth(2).unwrap().to_owned();
        assert_eq!(to("From: a@x\nTo: l@x\nReply-To: L <L@x>\n\n"), "To: a@x");
        assert_eq!(to("From: a@x\nTo: l@x\nReply-To: r@x\n\n"), "To: r@x");
        assert_eq!(to("From: me@x\nTo: alias@x\nCc: c@x\n\n"), "Cc: c@x");
    }

    #[test]
    fn the_address_it_was_sent_to_answers() {
        let from = |mail: &str| user().address_in(&Fields::read(mail.as_bytes()).unwrap());
        assert_eq!(from("From: a@x\nTo: l@x\n\n"), "me@x");
        assert_eq!(from("From: a@x\nDelivered-To: alias@x\n\n"), "alias@x");
        assert_eq!(
            from("From: a@x\nReceived: from b by c for <Alias@x>; now\n\n"),
            "alias@x"
        );
        let mut two = user();
        two.addresses.push("me@y.org".into());
        for (host, want) in [
            ("mx.y.org", "me@y.org"),
            ("y.org", "me@y.org"),
            ("noty.org", "me@x"),
        ] {
            let mail = format!("From: a@z\nReceived: from o\n by {host} (P) id 5; Tue\n\n");
            let fields = Fields::read(mail.as_bytes()).unwrap();
            assert_eq!(two.address_in(&fields), want, "{host}");
        }
        // Part of a longer address is a different address.
        assert_eq!(
            from("From: a@x\nReceived: from b for <not-alias@x.org>;\n\n"),
            "me@x"
        );
    }

    /// Text from a header must not become a header of the answer.
    #[test]
    fn decoded_line_breaks_stay_inside_their_header() {
        let evil = "=?utf-8?q?x=0ABcc:_evil@x?=";
        let mail = format!("From: {evil} <a@x>\nSubject: {evil}\nMessage-ID: <i@x>\n\n");
        let mail = Mail::new(mail.as_bytes()).unwrap();
        let text = headers(&mail, "id@x\nBcc: evil@x", &user(), true).text(true) + &body(&mail);
        assert!(!text.lines().any(|l| l.starts_with("Bcc")), "{text}");
    }

    #[test]
    fn a_name_cannot_add_recipients() {
        let list = encoded_list(&[Mailbox {
            name: "evil@x, Zoë".into(),
            address: "a@x".into(),
        }]);
        assert!(!list.contains(',') && list.ends_with("?= <a@x>"), "{list}");
    }

    #[test]
    fn one_address_is_one_address() {
        for good in ["a@x", "root", "john.doe", "\"a, b\"@x", "\"a\\\"b\"@x"] {
            assert!(is_one_address(good), "{good}");
        }
        for bad in [
            "",
            "a@x, b@y",
            "\"a\"b,evil@bad,\"c\"",
            "\"a\"",
            "\"a\"@",
            "a\tb@x",
            "a;b",
        ] {
            assert!(!is_one_address(bad), "{bad}");
        }
        // The decoded name is: "a"b,evil@bad,"c"
        let mail = "From: =?utf-8?q?=22a=22b=2Cevil=40bad=2C=22c=22?=\nTo: c@x\n\n";
        assert!(!made(mail, true).contains("evil"), "{}", made(mail, true));
    }

    #[test]
    fn base64_pads() {
        assert_eq!(
            ["", "f", "fo", "foo", "foob"].map(|s| base64(s.as_bytes())),
            ["", "Zg==", "Zm8=", "Zm9v", "Zm9vYg=="]
        );
    }

    #[test]
    fn other_scripts_are_encoded() {
        assert_eq!(encoded("Re: plain"), "Re: plain");
        assert_eq!(encoded("Re: C\u{e9} x"), "Re: =?utf-8?B?Q8Op?= x");
        let long = encoded(&"\u{4e2d}".repeat(100));
        assert!(long.split(' ').all(|w| w.len() <= 75), "{long}");
        let back = crate::message::decode_text(long.as_bytes());
        assert_eq!(back, "\u{4e2d}".repeat(100));
    }

    #[test]
    fn long_headers_are_folded() {
        let text = folded("References", &["<0123456789@example.org>"; 9].join(" "));
        assert!(text.lines().all(|l| l.len() <= 78), "{text}");
        assert!(text.lines().skip(1).all(|l| l.starts_with("\t<")));
    }

    #[test]
    fn parts_are_kept_apart() {
        let mail = "From: a@x\nContent-Type: multipart/mixed; boundary=B\n\n--B\n\none\n--B\n\
                    Content-Type: text/html\n\n<b>\n--B\nContent-Disposition: attachment; filename=f\n\nz\n--B--\n";
        assert_eq!(
            body(&Mail::new(mail.as_bytes()).unwrap()),
            "a@x wrote:\n> one\nNon-text part: text/html\nAttachment: f (text/plain)\n"
        );
    }
}

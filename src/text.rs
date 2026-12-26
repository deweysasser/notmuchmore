//! Words, stems and HTML-to-text (§5.4, IDX-9).
//!
//! Output is in the format of the `fts5_pretok` crate: each word, followed by
//! its stem at the same position. Stems start with `Z`, which no lower-cased
//! word can.

use rust_stemmers::{Algorithm, Stemmer};
use std::collections::HashMap;
use std::sync::LazyLock;
use unicode_normalization::char::is_combining_mark;

/// Longest word indexed, in bytes. Longer runs are encoded data, not words.
pub const MAX_WORD: usize = 64;
/// Bound on the tokens of one text column of one file, in bytes.
pub const MAX_TEXT: usize = if cfg!(test) { 1 << 20 } else { 64 << 20 };
/// A token no word can equal. It takes a position, so phrases cannot cross it.
const GAP: &str = "\x1d\x1f";
/// Bound on the stem cache; words in mail are heavily skewed, so clearing is rare.
const MAX_CACHED_STEMS: usize = 200_000;

pub fn is_word_char(c: char) -> bool {
    if c.is_ascii() {
        c.is_ascii_alphanumeric() || c == '_'
    } else {
        c.is_alphanumeric() || is_combining_mark(c)
    }
}

fn split(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c| !is_word_char(c)).filter(|w| !w.is_empty())
}

fn lower_into(word: &str, out: &mut String) {
    out.clear();
    if word.is_ascii() {
        out.push_str(word);
        out.make_ascii_lowercase();
    } else {
        out.extend(word.chars().flat_map(char::to_lowercase));
    }
}

/// A word from a query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Word {
    /// Lower-cased text.
    pub text: String,
    /// Whether the user capitalized it, which turns stemming off (QRY-7).
    pub capitalized: bool,
}

/// Splits query text by the same rules as the index. `None` if there is a
/// word that is too long to be in it, since the rest alone would match more.
pub fn words(text: &str) -> Option<Vec<Word>> {
    if split(text).any(|w| w.len() > MAX_WORD) {
        return None;
    }
    let words = split(text)
        .map(|w| {
            let mut text = String::new();
            lower_into(w, &mut text);
            Word {
                text,
                capitalized: w.chars().next().is_some_and(char::is_uppercase),
            }
        })
        .collect();
    Some(words)
}

/// The indexed form of a lower-cased word's stem.
pub fn stem(word: &str) -> String {
    format!("Z{}", Stemmer::create(Algorithm::English).stem(word))
}

/// Turns text into index tokens. Keeps a stem cache, so reuse one per thread.
pub struct Tokenizer {
    stemmer: Stemmer,
    stems: HashMap<Box<str>, Box<str>>,
    word: String,
}

impl Default for Tokenizer {
    fn default() -> Self {
        Self::new()
    }
}

impl Tokenizer {
    pub fn new() -> Self {
        Tokenizer {
            stemmer: Stemmer::create(Algorithm::English),
            stems: HashMap::new(),
            word: String::new(),
        }
    }

    /// Appends the tokens of `text`.
    pub fn index(&mut self, text: &str, out: &mut String) {
        self.index_with(text, None, out);
    }

    /// Like `index`, and also adds each token as `<name>:<token>` at the same
    /// position, so that one column can serve every user-defined header.
    pub fn index_named(&mut self, text: &str, name: &str, out: &mut String) {
        self.index_with(text, Some(name), out);
    }

    fn index_with(&mut self, text: &str, name: Option<&str>, out: &mut String) {
        for w in split(text) {
            if out.len() >= MAX_TEXT {
                return;
            }
            if w.len() > MAX_WORD {
                self.gap(out);
                continue;
            }
            lower_into(w, &mut self.word);
            if self.stems.len() >= MAX_CACHED_STEMS {
                self.stems.clear();
            }
            if !self.stems.contains_key(self.word.as_str()) {
                let stem = self.stemmer.stem(&self.word).into_owned();
                self.stems.insert(self.word.as_str().into(), stem.into());
            }
            let stem = &self.stems[self.word.as_str()];
            out.push_str(&self.word);
            out.push('\x1f');
            out.push_str("\x1eZ");
            out.push_str(stem);
            out.push('\x1f');
            if let Some(name) = name {
                for (z, t) in [("", self.word.as_str()), ("Z", stem)] {
                    out.push('\x1e');
                    out.push_str(name);
                    out.push(':');
                    out.push_str(z);
                    out.push_str(t);
                    out.push('\x1f');
                }
            }
        }
    }

    /// Separates two texts, so that no phrase matches across them (DAT-10).
    pub fn gap(&self, out: &mut String) {
        if !out.is_empty() && !out.ends_with(GAP) {
            out.push_str(GAP);
        }
    }
}

/// Visible text of an HTML document. Tolerates any input.
pub fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    let mut tags = TagScanner { quotes: true };
    while let Some(lt) = rest.find('<') {
        decode_entities(&rest[..lt], &mut out);
        let tag = &rest[lt..];
        if let Some(body) = tag.strip_prefix("<!--") {
            rest = body.find("-->").map_or("", |n| &body[n + 3..]);
            continue;
        }
        // "a < b" is text, not a tag.
        if !tag[1..].starts_with(|c: char| c.is_ascii_alphabetic() || "/!?".contains(c)) {
            out.push('<');
            rest = &tag[1..];
            continue;
        }
        let name: String = tag[1..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '/')
            .map(|c| c.to_ascii_lowercase())
            .collect();
        rest = &tag[tags.end(tag)..];
        if name == "script" || name == "style" {
            rest = after_close(rest, &name, &mut tags);
        }
        if !is_inline(&name) {
            out.push(' ');
        }
    }
    decode_entities(rest, &mut out);
    out
}

/// Finds where tags end.
struct TagScanner {
    /// Cleared by the first quote that never closes. Rescanning to the end of
    /// the text for every later tag would take quadratic time.
    quotes: bool,
}

impl TagScanner {
    /// Offset just past a tag, honoring quoted attribute values.
    fn end(&mut self, tag: &str) -> usize {
        if self.quotes {
            let mut quote = None;
            let mut after_eq = false;
            for (i, b) in tag.bytes().enumerate() {
                match quote {
                    Some(q) if b == q => quote = None,
                    Some(_) => {}
                    None if b == b'>' => return i + 1,
                    None if after_eq && (b == b'"' || b == b'\'') => quote = Some(b),
                    None => {}
                }
                if !b.is_ascii_whitespace() {
                    after_eq = b == b'=';
                }
            }
            self.quotes = false;
        }
        // An unclosed quote must not swallow the rest of the message.
        tag.find('>').map_or(tag.len(), |n| n + 1)
    }
}

fn after_close<'a>(text: &'a str, name: &str, tags: &mut TagScanner) -> &'a str {
    let mut from = 0;
    while let Some(n) = text[from..].find("</") {
        let at = from + n;
        let tail = &text.as_bytes()[at + 2..];
        if tail.len() >= name.len() && tail[..name.len()].eq_ignore_ascii_case(name.as_bytes()) {
            return &text[at + tags.end(&text[at..])..];
        }
        from = at + 2;
    }
    ""
}

/// Tags that do not separate words, as in `<b>w</b>ord`.
fn is_inline(name: &str) -> bool {
    const INLINE: &[&str] = &[
        "a", "abbr", "b", "big", "code", "em", "font", "i", "s", "small", "span", "strike",
        "strong", "sub", "sup", "tt", "u", "wbr",
    ];
    INLINE.contains(&name.trim_start_matches('/'))
}

fn decode_entities(text: &str, out: &mut String) {
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp + 1..];
        let len = tail
            .bytes()
            .take(32)
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'#')
            .count();
        match entity(&tail[..len]) {
            Some(c) => {
                out.push(c);
                rest = tail[len..].strip_prefix(';').unwrap_or(&tail[len..]);
            }
            None => {
                out.push('&');
                rest = tail;
            }
        }
    }
    out.push_str(rest);
}

fn entity(name: &str) -> Option<char> {
    if name.is_empty() {
        return None;
    }
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse().ok()?,
        };
        return char::from_u32(code).filter(|c| !c.is_control() || c.is_whitespace());
    }
    /// HTML 4 Latin-1 entities, in order from U+00A0.
    const LATIN1: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy \
        reg macr deg plusmn sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 \
        frac34 iquest Agrave Aacute Acirc Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml \
        Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute Ocirc Otilde Ouml times Oslash Ugrave \
        Uacute Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml aring aelig ccedil \
        egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde \
        ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" | "lsquo" | "rsquo" => '\'',
        "ldquo" | "rdquo" => '"',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "hellip" => '\u{2026}',
        "bull" => '\u{2022}',
        "euro" => '\u{20ac}',
        "trade" => '\u{2122}',
        "OElig" => '\u{152}',
        "oelig" => '\u{153}',
        "Scaron" => '\u{160}',
        "scaron" => '\u{161}',
        "Yuml" => '\u{178}',
        _ => {
            static BY_NAME: LazyLock<HashMap<&str, char>> =
                LazyLock::new(|| LATIN1.split_whitespace().zip('\u{a0}'..='\u{ff}').collect());
            *BY_NAME.get(name)?
        }
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Checks that `work` on four times as much takes about four times as
    /// long. An absolute limit would depend on the machine and its load.
    pub(crate) fn assert_linear(what: &str, n: usize, work: impl Fn(usize)) {
        let time = |n: usize| {
            (0..3)
                .map(|_| {
                    let start = std::time::Instant::now();
                    work(n);
                    start.elapsed().as_secs_f64()
                })
                .fold(f64::MAX, f64::min)
        };
        // Something else may have used the machine during one of the two, but
        // quadratic work fails every time.
        let mut seen = Vec::new();
        for _ in 0..4 {
            let (one, four) = (time(n), time(4 * n));
            if four < one * 9.0 + 0.01 {
                return;
            }
            seen.push((one, four));
        }
        panic!("{what}: seconds for 1 and 4 times the work: {seen:?}");
    }

    fn index(text: &str) -> String {
        let mut out = String::new();
        Tokenizer::new().index(text, &mut out);
        out
    }

    #[test]
    fn stem_and_exact_share_position() {
        assert_eq!(
            index("Running fast"),
            "running\x1f\x1eZrun\x1ffast\x1f\x1eZfast\x1f"
        );
        assert_eq!(stem("running"), "Zrun");
    }

    #[test]
    fn phrase_does_not_cross_gap() {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        fts5_pretok::register(&c).unwrap();
        c.execute_batch("CREATE VIRTUAL TABLE t USING fts5(a, tokenize='pretok')")
            .unwrap();
        let (mut t, mut out) = (Tokenizer::new(), String::new());
        t.gap(&mut out);
        assert_eq!(out, "");
        t.index("one two", &mut out);
        t.gap(&mut out);
        t.index("three", &mut out);
        c.execute("INSERT INTO t VALUES(?)", [&out]).unwrap();
        let n = |q: &str| -> i64 {
            c.query_row("SELECT count(*) FROM t WHERE t MATCH ?", [q], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(n("\"one\x1ftwo\x1f\""), 1);
        assert_eq!(n("\"two\x1fthree\x1f\""), 0);
        // Nor a word that was left out.
        out.clear();
        t.index(&format!("four {} five", "x".repeat(65)), &mut out);
        c.execute("INSERT INTO t VALUES(?)", [&out]).unwrap();
        assert_eq!(n("\"four\x1f\""), 1);
        assert_eq!(n("\"four\x1ffive\x1f\""), 0);
    }

    #[test]
    fn named_tokens() {
        let mut out = String::new();
        Tokenizer::new().index_named("Devs", "List", &mut out);
        assert_eq!(
            out,
            "devs\x1f\x1eZdev\x1f\x1eList:devs\x1f\x1eList:Zdev\x1f"
        );
    }

    #[test]
    fn accents_kept() {
        assert_ne!(index("café"), index("cafe"));
        // A decomposed accent stays inside its word.
        assert_eq!(words("cafe\u{301}s").unwrap().len(), 1);
    }

    #[test]
    fn long_tokens_dropped() {
        assert_eq!(index(&"x".repeat(65)), "");
        assert_ne!(index(&"x".repeat(64)), "");
    }

    #[test]
    fn query_words() {
        let w = words("user@Host.com").unwrap();
        let flat: Vec<_> = w.iter().map(|w| (w.text.as_str(), w.capitalized)).collect();
        assert_eq!(flat, [("user", false), ("host", true), ("com", false)]);
    }

    #[test]
    fn html_entities_decoded() {
        assert_eq!(
            html_to_text("vis&eacute;ible &#233; &#xe9; AT&T &yuml;"),
            "viséible é é AT&T ÿ"
        );
    }

    #[test]
    fn script_and_style_skipped() {
        assert_eq!(
            html_to_text("a<script>if(x<y)evil()</SCRIPT >b<style>c</style>d").replace(' ', ""),
            "abd"
        );
        assert_eq!(html_to_text("a<script>never closed"), "a ");
    }

    #[test]
    fn html_tags() {
        assert_eq!(html_to_text("<b class=\"attr>x\">w</b>ord"), "word");
        assert_eq!(html_to_text("one<br>two<p>three"), "one two three");
        assert_eq!(html_to_text("a < b <!-- gone --> c"), "a < b  c");
        assert_eq!(html_to_text("<a href=\"unclosed>text"), "text");
        assert_eq!(html_to_text("tail <"), "tail <");
    }

    #[test]
    fn unclosed_quotes_are_linear() {
        for unit in [
            "<a=\">\"",
            "<a=\">",
            "<script></script <a=\">",
            "<!--",
            "&#",
            "</a='>'>",
        ] {
            assert_linear(unit, 100_000 / unit.len(), |n| {
                html_to_text(&unit.repeat(n));
            });
        }
    }

    #[test]
    fn text_is_bounded() {
        let mut out = String::new();
        let mut t = Tokenizer::new();
        for _ in 0..3 {
            t.index(&"word ".repeat(MAX_TEXT / 4), &mut out);
        }
        assert!(out.len() > MAX_TEXT / 2 && out.len() < MAX_TEXT + 1000);
    }

    #[test]
    fn many_ampersands_are_cheap() {
        // Compared with plain text, so that a slow machine does not matter.
        let time = |s: String| {
            let start = std::time::Instant::now();
            std::hint::black_box(html_to_text(&s));
            start.elapsed().as_secs_f64()
        };
        let plain = time("&lt; ".repeat(100_000));
        let odd = time("&a &".repeat(100_000));
        assert!(odd < plain * 8.0, "{odd} against {plain}");
    }
}

//! The infix query language (§8): from text to AST to matching messages.
//!
//! Anything this version cannot answer is an error. A silently wrong match is
//! worst with `tag`, so in doubt a term matches nothing rather than everything.

use crate::error::{Error, Result};
use crate::fields::{self, By, Key, Pattern, Test};
use crate::set::Set;
use crate::text::{self, Word};
use crate::when;
use chrono::{DateTime, Local};
use rusqlite::{Connection, OptionalExtension, ToSql};
use std::cell::Cell;
use std::collections::BTreeMap;

/// Nesting allowed in a query, so that parsing cannot exhaust the stack.
const MAX_DEPTH: usize = 200;
/// Queries inside queries, such as saved ones.
const MAX_LEVEL: usize = 20;
const MAX_EXPANDED: usize = 1_000_000;
/// How far apart words can be for `NEAR` and `ADJ`.
const NEAR: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub enum Node {
    All,
    Nothing,
    And(Vec<Node>),
    Or(Vec<Node>),
    Xor(Box<Node>, Box<Node>),
    Not(Box<Node>),
    Text(Text),
    Tag(String),
    Ids(Vec<String>),
    Thread(i64),
    Path {
        dir: String,
        below: bool,
    },
    Folder(String),
    Property(String, String),
    /// A stored value for which a test holds.
    Stored(Key, Test),
    /// Inclusive bounds.
    Date(i64, i64),
    /// Inclusive bounds; negative ones count back from the last change.
    Changed(i64, i64),
    Near(Near),
    HasWords(Field),
    /// Shares a value with some message that matches.
    Sharing(By, Box<Node>),
}

/// Words near each other. The first and the last are at most `span` apart.
#[derive(Debug, Clone, PartialEq)]
pub struct Near {
    pub field: Field,
    pub words: Vec<String>,
    pub span: i64,
    pub ordered: bool,
}

/// What a query's meaning depends on besides its text.
#[derive(Debug, Clone)]
pub struct Scope {
    /// User-defined prefixes.
    pub headers: Vec<String>,
    /// Settings `query.*` and `squery.*`, by full name.
    pub saved: BTreeMap<String, String>,
    pub now: DateTime<Local>,
    /// How much has been read while expanding one query.
    pub spent: Cell<usize>,
}

impl Scope {
    /// Counts work done for saved queries. They can use each other, so a few
    /// short ones could otherwise grow without limit.
    pub(crate) fn spend(&self, n: usize) -> Result<()> {
        self.spent.set(self.spent.get().saturating_add(n));
        if self.spent.get() > MAX_EXPANDED {
            return Err(Error::msg("Error: the query is too large."));
        }
        Ok(())
    }
}

impl Default for Scope {
    fn default() -> Self {
        Scope {
            headers: Vec::new(),
            saved: BTreeMap::new(),
            now: Local::now(),
            spent: Cell::new(0),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub field: Field,
    pub words: Vec<String>,
    pub stem: bool,
    /// The last word is only the start of one.
    pub prefix: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Field {
    Any,
    Column(&'static str),
    /// A user-defined prefix.
    Header(String),
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Open,
    Close,
    And,
    Or,
    Xor,
    /// The word `not`: covers every term up to the next operator.
    Not,
    /// A `-` before a term: covers only that one.
    Minus,
    Star,
    /// `NEAR` or `ADJ`, as written, with its distance.
    Near {
        text: String,
        distance: i64,
        ordered: bool,
    },
    /// A term, with the prefix it was written with.
    Term(Option<String>, Node),
}

struct Lexer<'a> {
    rest: &'a str,
    /// Groups that are open here.
    open: usize,
    /// An unquoted ID in a group had brackets, which may be its own.
    unsure: bool,
    /// Such an ID was certainly read wrongly, or a later one was.
    clash: bool,
    scope: &'a Scope,
    /// Where words without a prefix are looked for.
    field: Field,
    level: usize,
    warnings: Vec<String>,
}

/// Reads a quoted string after its opening quote; `""` stands for a quote.
fn quoted(rest: &mut &str) -> String {
    let mut out = String::new();
    loop {
        let Some(n) = rest.find('"') else {
            out.push_str(rest);
            *rest = "";
            return out;
        };
        out.push_str(&rest[..n]);
        *rest = &rest[n + 1..];
        match rest.strip_prefix('"') {
            Some(r) => {
                out.push('"');
                *rest = r;
            }
            None => return out,
        }
    }
}

fn take<'a>(rest: &mut &'a str, stop: impl Fn(char) -> bool) -> &'a str {
    let n = rest.find(stop).unwrap_or(rest.len());
    let (word, tail) = rest.split_at(n);
    *rest = tail;
    word
}

/// Reads an unquoted ID. Its sender chose it, and scripts put it into longer
/// queries, so what is inside must not act as syntax (QRY-20). Only a blank ends
/// it, or those `)` at its end that can close one of the `open` groups.
fn take_id<'a>(rest: &mut &'a str, open: usize) -> &'a str {
    let word = &rest[..rest.find(BLANK).unwrap_or(rest.len())];
    let closing = word.len() - word.trim_end_matches(')').len();
    let (id, tail) = rest.split_at(word.len() - closing.min(open));
    *rest = tail;
    id
}

/// Whether a value that starts with a quote is an ID that does, rather than a
/// quoted ID. After a quoted one comes a blank, a `)` that ends a group, or
/// nothing.
fn quotes_belong_to_id(value: &str) -> bool {
    let mut rest = &value[1..];
    quoted(&mut rest);
    let word = &rest[..rest.find(BLANK).unwrap_or(rest.len())];
    !word.bytes().all(|b| b == b')')
}

/// A piece of a query, for a message about it.
pub(crate) fn shown(text: &str) -> String {
    crate::search::sanitize(&text.chars().take(100).collect::<String>())
}

/// Finds `text`, as a phrase if it has several words.
pub(crate) fn text_node(field: Field, text: &str, is_quoted: bool) -> Node {
    let words: Vec<Word> = text::words(text).unwrap_or_default();
    if words.is_empty() {
        return Node::Nothing;
    }
    // In `foo-*` the word before the star is complete.
    let prefix = !is_quoted
        && text
            .strip_suffix('*')
            .is_some_and(|t| t.ends_with(text::is_word_char));
    let stem = !is_quoted && !prefix && words.len() == 1 && !words[0].capitalized;
    Node::Text(Text {
        field,
        words: words.into_iter().map(|w| w.text).collect(),
        stem,
        prefix,
    })
}

/// The column of a built-in text prefix.
pub(crate) fn text_field(prefix: &str, scope: &Scope) -> Option<Field> {
    Some(match prefix {
        "body" => Field::Column("c_body"),
        "from" => Field::Column("c_from"),
        "to" => Field::Column("c_to"),
        "subject" => Field::Column("c_subject"),
        "attachment" => Field::Column("c_attachment"),
        "mimetype" => Field::Column("c_mimetype"),
        p if scope.headers.iter().any(|h| h == p) => Field::Header(p.to_owned()),
        _ => return None,
    })
}

/// `path:x`, and `path:x/**` for everything below.
pub(crate) fn path_node(value: &str) -> Node {
    let trimmed = value.strip_suffix('/').unwrap_or(value);
    match trimmed.strip_suffix("**") {
        Some("") => Node::Path {
            dir: String::new(),
            below: true,
        },
        Some(d) if d.ends_with('/') => Node::Path {
            dir: d[..d.len() - 1].to_owned(),
            below: true,
        },
        _ => Node::Path {
            dir: trimmed.to_owned(),
            below: false,
        },
    }
}

/// `lastmod:` bounds.
pub(crate) fn changed(from: &str, to: &str) -> Result<Node> {
    let bound = |t: &str, open: i64| {
        if t.is_empty() {
            return Ok(open);
        }
        t.parse()
            .map_err(|_| Error::msg(format!("Error: bad 'lastmod:' bound '{t}'.")))
    };
    Ok(Node::Changed(bound(from, 0)?, bound(to, i64::MAX)?))
}

impl Lexer<'_> {
    /// Like [`text_node`], and says so if there is nothing to look for.
    fn text(&mut self, field: Field, text: &str, is_quoted: bool) -> Node {
        let node = text_node(field, text, is_quoted);
        if node == Node::Nothing && !text.is_empty() {
            self.warnings.push(format!(
                "Warning: '{}' matches nothing, because it has no words or one that is too long.",
                shown(text)
            ));
        }
        node
    }

    fn tokens(&mut self) -> Result<Vec<Token>> {
        let mut out = Vec::new();
        loop {
            self.rest = self.rest.trim_start();
            let Some(c) = self.rest.chars().next() else {
                return Ok(out);
            };
            let tail = &self.rest[c.len_utf8()..];
            match c {
                '(' => {
                    self.open += 1;
                    out.push(Token::Open);
                }
                ')' => {
                    self.open = self.open.saturating_sub(1);
                    out.push(Token::Close);
                }
                '-' | '+' if tail.starts_with(|c: char| !c.is_whitespace() && c != ')') => {
                    if c == '-' {
                        out.push(Token::Minus);
                    }
                }
                '*' if tail.is_empty() || tail.starts_with([' ', ')', '\t', '\n']) => {
                    out.push(Token::Star)
                }
                '"' => {
                    self.rest = tail;
                    let phrase = quoted(&mut self.rest);
                    let node = self.text(self.field.clone(), &phrase, true);
                    out.push(Token::Term(None, node));
                    continue;
                }
                _ => {
                    let token = self.word()?;
                    out.push(token);
                    continue;
                }
            }
            self.rest = tail;
        }
    }

    fn word(&mut self) -> Result<Token> {
        let name_len = self
            .rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '.'))
            .unwrap_or(self.rest.len());
        let name = &self.rest[..name_len];
        if name_len > 0 && self.rest[name_len..].starts_with(':') {
            let after = &self.rest[name_len + 1..];
            if let Some(node) = self.prefixed(name, after)? {
                return Ok(Token::Term(Some(name.to_owned()), node));
            }
            if after.starts_with(|c: char| c.is_alphanumeric() || c == '"') {
                self.warnings.push(format!(
                    "Warning: unknown prefix '{name}:' is searched for as text."
                ));
            }
        }
        let start = self.rest;
        let word = take(&mut self.rest, |c| c.is_whitespace() || "()\"".contains(c));
        if word.is_empty() {
            // Cannot happen for the characters `tokens` leaves to us, but a
            // lexer that does not advance would never end.
            self.rest = &start[start.chars().next().map_or(0, char::len_utf8)..];
        }
        let lower = word.to_ascii_lowercase();
        match lower.as_str() {
            "and" => return Ok(Token::And),
            "or" => return Ok(Token::Or),
            "xor" => return Ok(Token::Xor),
            "not" => return Ok(Token::Not),
            _ => {}
        }
        for (op, ordered) in [("near", false), ("adj", true)] {
            let distance = match lower.strip_prefix(op) {
                Some("") => Some(NEAR),
                Some(d) => d.strip_prefix('/').and_then(|d| d.parse().ok()),
                None => None,
            };
            if let Some(distance) = distance.filter(|d| (1..=10_000).contains(d)) {
                return Ok(Token::Near {
                    text: word.to_owned(),
                    distance,
                    ordered,
                });
            }
        }
        if let Some((a, b)) = word.split_once("..")
            && (a.len() + b.len() > 0)
            && a.bytes().chain(b.bytes()).all(|b| b.is_ascii_digit())
        {
            let bound = |t: &str, open| if t.is_empty() { Ok(open) } else { t.parse() };
            let (Ok(a), Ok(b)) = (bound(a, i64::MIN), bound(b, i64::MAX)) else {
                return Err(Error::msg(format!("Error: bad time range '{word}'.")));
            };
            return Ok(Token::Term(None, Node::Date(a, b)));
        }
        Ok(Token::Term(
            None,
            self.text(self.field.clone(), word, false),
        ))
    }

    /// Reads the value of a known prefix, or returns `None`.
    fn prefixed(&mut self, name: &str, after: &str) -> Result<Option<Node>> {
        let known = [
            "tag", "is", "id", "mid", "thread", "path", "folder", "property", "query", "sexp",
            "date", "lastmod",
        ];
        let field = text_field(name, self.scope);
        if field.is_none() && !known.contains(&name) {
            return Ok(None);
        }
        // `self.rest` outlives this call, so take the value from it.
        self.rest = &self.rest[self.rest.len() - after.len()..];
        let is_id = matches!(name, "id" | "mid");
        let is_quoted = self.rest.starts_with('"') && !(is_id && quotes_belong_to_id(self.rest));
        let value = if is_id && !is_quoted && !is_regex_start(self.rest) {
            let before = self.rest;
            let id = take_id(&mut self.rest, self.open);
            let word = &before[..id.len() + usize::from(self.rest.starts_with(')'))];
            // Now a `)` is left over: an earlier ID may have taken its place.
            self.clash |= self.unsure && id.ends_with(')');
            self.unsure |= self.open > 0 && word.contains(['(', ')']);
            id.to_owned()
        } else if is_quoted {
            self.rest = &self.rest[1..];
            quoted(&mut self.rest)
        } else if self.rest.starts_with('(') {
            return Err(Error::msg(format!(
                "Error: write {name}:\"(...)\" with quotes to group words."
            )));
        } else if field.is_some() && !is_regex_start(self.rest) {
            take(&mut self.rest, |c| c.is_whitespace() || "()\"".contains(c)).to_owned()
        } else {
            take(&mut self.rest, |c| c.is_whitespace() || c == ')').to_owned()
        };
        let key = match name {
            "tag" | "is" => Some(Key::Tag),
            "mid" => Some(Key::Id),
            "from" => Some(Key::From),
            "subject" => Some(Key::Subject),
            "path" => Some(Key::Path),
            "folder" => Some(Key::Folder),
            _ => None,
        };
        if let Some(key) = key.filter(|_| is_regex_start(&value)) {
            let inner = value[1..].strip_suffix('/').ok_or_else(|| {
                Error::msg(format!(
                    "Error: '{name}:{value}' lacks the final '/' of a regular expression. \
                     Put it in quotes if it contains spaces or parentheses."
                ))
            })?;
            return Ok(Some(Node::Stored(key, Test::Regex(Pattern::new(inner)?))));
        }
        if let Some(field) = field {
            return Ok(Some(self.text_value(field, &value, is_quoted)?));
        }
        Ok(Some(match name {
            "path" => path_node(&value),
            "folder" => Node::Folder(value.strip_suffix('/').unwrap_or(&value).to_owned()),
            "date" => {
                let (a, b) = when::range(&value, self.scope.now)?;
                Node::Date(a, b)
            }
            "lastmod" => match value.split_once("..") {
                Some((a, b)) => changed(a, b)?,
                None if value.is_empty() => {
                    return Err(Error::msg("Error: 'lastmod:' needs a range."));
                }
                None => changed(&value, &value)?,
            },
            "query" => self.saved(&value)?,
            "sexp" => crate::sexp::parse_at(&value, self.scope, self.level + 1)?,
            _ if value.is_empty() => Node::Nothing,
            "tag" | "is" => Node::Tag(value),
            "id" | "mid" => Node::Ids(vec![value]),
            "thread" if value.starts_with('{') => {
                let inner = value[1..].strip_suffix('}').ok_or_else(|| {
                    Error::msg(
                        "Error: 'thread:{' lacks its '}'. Put it in quotes if it contains spaces.",
                    )
                })?;
                let node = self.nested(inner, Field::Any)?;
                Node::Sharing(By::Key(Key::Thread), Box::new(node))
            }
            "thread" => fields::thread_id(&value).map_or(Node::Nothing, Node::Thread),
            _ => match value.split_once('=') {
                Some((k, v)) => Node::Property(k.to_owned(), v.to_owned()),
                None => Node::Nothing,
            },
        }))
    }

    fn text_value(&mut self, field: Field, value: &str, is_quoted: bool) -> Result<Node> {
        // `subject:"(a b)"` means both words in any order (QRY-12).
        let Some(inner) = value.trim().strip_prefix('(').filter(|_| is_quoted) else {
            return Ok(self.text(field, value, is_quoted));
        };
        let inner = inner.strip_suffix(')').unwrap_or(inner);
        self.nested(inner, field)
    }

    /// A query inside this one.
    fn nested(&mut self, text: &str, field: Field) -> Result<Node> {
        // An unset variable in a script can leave this empty. As a query of its
        // own that means every message, which `tag` would then change.
        match text.trim() {
            "" => return Err(Error::msg("Error: the query inside the brackets is empty.")),
            "*" => return Ok(Node::HasWords(field)),
            _ => {}
        }
        let q = parse_at(text, self.scope, field, self.level + 1)?;
        self.warnings.extend(q.warnings);
        Ok(q.node)
    }

    /// `query:name`. An unknown one is an error: with `tag`, matching nothing
    /// or everything instead could go unnoticed.
    fn saved(&mut self, name: &str) -> Result<Node> {
        let text = saved_query(self.scope, name)?;
        self.nested(text, Field::Any)
    }
}

/// The text of a saved query.
pub(crate) fn saved_query<'a>(scope: &'a Scope, name: &str) -> Result<&'a str> {
    scope
        .saved
        .get(&format!("query.{name}"))
        .map(String::as_str)
        .ok_or_else(|| Error::msg(format!("Error: there is no saved query named '{name}'.")))
}

/// Joins `a NEAR b` into one term. Without a plain word on both sides these
/// are ordinary words.
fn join_near(tokens: Vec<Token>, field: &Field) -> Result<Vec<Token>> {
    let word = |t: Option<&Token>| match t {
        Some(Token::Term(None, Node::Text(t))) if t.words.len() == 1 && !t.prefix => {
            Some(t.words[0].clone())
        }
        _ => None,
    };
    let mut out: Vec<Token> = Vec::with_capacity(tokens.len());
    let mut i = 0;
    while i < tokens.len() {
        let Token::Near {
            text,
            distance,
            ordered,
        } = &tokens[i]
        else {
            out.push(tokens[i].clone());
            i += 1;
            continue;
        };
        let (Some(a), Some(b)) = (word(out.last()), word(tokens.get(i + 1))) else {
            if text.starts_with(char::is_uppercase) && text != "Near" && text != "Adj" {
                return Err(Error::msg(format!(
                    "Error: '{text}' needs a single word on each side."
                )));
            }
            out.push(Token::Term(None, text_node(field.clone(), text, false)));
            i += 1;
            continue;
        };
        out.pop();
        let (mut words, mut far) = (vec![a, b], *distance);
        i += 2;
        while let Some(Token::Near {
            distance,
            ordered: same,
            ..
        }) = tokens.get(i)
            && let Some(w) = word(tokens.get(i + 1))
        {
            if same != ordered {
                return Err(Error::msg("Error: NEAR and ADJ cannot be mixed."));
            }
            words.push(w);
            far = far.max(*distance);
            i += 2;
        }
        out.push(Token::Term(
            None,
            Node::Near(Near {
                field: field.clone(),
                // The reference lets each further word widen the window.
                span: far + words.len() as i64 - 2,
                words,
                ordered: *ordered,
            }),
        ));
    }
    Ok(out)
}

fn is_regex_start(v: &str) -> bool {
    v.starts_with('/')
}

fn join(mut nodes: Vec<Node>, and: bool) -> Node {
    match nodes.len() {
        0 => Node::Nothing,
        1 => nodes.remove(0),
        _ if and => Node::And(nodes),
        _ => {
            // Results of `search` are written as long lists of IDs (FMT-4).
            if nodes.iter().all(|n| matches!(n, Node::Ids(_))) {
                let ids = nodes
                    .into_iter()
                    .flat_map(|n| if let Node::Ids(v) = n { v } else { Vec::new() });
                return Node::Ids(ids.collect());
            }
            Node::Or(nodes)
        }
    }
}

struct Parser {
    tokens: std::iter::Peekable<std::vec::IntoIter<Token>>,
    depth: usize,
}

impl Parser {
    fn eat(&mut self, t: &Token) -> bool {
        self.tokens.next_if_eq(t).is_some()
    }

    fn or(&mut self) -> Result<Node> {
        let mut any = vec![self.xor()?];
        while self.eat(&Token::Or) {
            any.push(self.xor()?);
        }
        Ok(join(any, false))
    }

    fn xor(&mut self) -> Result<Node> {
        let mut left = self.and()?;
        while self.eat(&Token::Xor) {
            left = Node::Xor(Box::new(left), Box::new(self.and()?));
        }
        Ok(left)
    }

    fn and(&mut self) -> Result<Node> {
        let mut all = vec![self.run(false)?];
        while self.eat(&Token::And) {
            all.push(self.run(false)?);
        }
        Ok(join(all, true))
    }

    /// Terms with no operator between them: those with the same prefix are
    /// alternatives, and everything else must match (QRY-3). `negated` is
    /// for the terms after `not`.
    fn run(&mut self, negated: bool) -> Result<Node> {
        let mut all: Vec<Node> = Vec::new();
        let mut groups: Vec<(String, Vec<Node>)> = Vec::new();
        loop {
            match self.tokens.peek() {
                Some(Token::Term(..)) => {
                    let Some(Token::Term(prefix, node)) = self.tokens.next() else {
                        unreachable!()
                    };
                    match prefix {
                        None => all.push(node),
                        Some(p) => match groups.iter_mut().find(|(q, _)| *q == p) {
                            Some((_, g)) => g.push(node),
                            None => groups.push((p, vec![node])),
                        },
                    }
                }
                // Inside `not`, another one starts over, so that in
                // `a not b not c` neither may match.
                Some(Token::Not | Token::Minus)
                    if negated && !(all.is_empty() && groups.is_empty()) =>
                {
                    break;
                }
                Some(Token::Not) => {
                    self.tokens.next();
                    self.enter()?;
                    all.push(Node::Not(Box::new(self.run(true)?)));
                    self.depth -= 1;
                }
                Some(Token::Minus) => {
                    self.tokens.next();
                    all.push(Node::Not(Box::new(self.single()?)));
                }
                Some(Token::Open) => all.push(self.single()?),
                Some(Token::Star) => {
                    return Err(Error::msg(
                        "Error: syntax error in query: '*' must be the whole query.",
                    ));
                }
                _ if all.is_empty() && groups.is_empty() => {
                    return Err(Error::msg(
                        "Error: syntax error in query: an operator is missing a term.",
                    ));
                }
                _ => break,
            }
        }
        let mut nodes: Vec<Node> = groups.into_iter().map(|(_, g)| join(g, false)).collect();
        nodes.extend(all);
        Ok(join(nodes, true))
    }

    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err(Error::msg("Error: query is nested too deeply."));
        }
        Ok(())
    }

    /// One term, or a query in parentheses.
    fn single(&mut self) -> Result<Node> {
        self.enter()?;
        let node = match self.tokens.next() {
            Some(Token::Minus) => Node::Not(Box::new(self.single()?)),
            Some(Token::Term(_, node)) => node,
            Some(Token::Open) => {
                // A missing `)` is tolerated (QRY-4).
                if self.tokens.peek().is_none() || self.eat(&Token::Close) {
                    Node::Nothing
                } else {
                    let node = self.or()?;
                    self.eat(&Token::Close);
                    node
                }
            }
            _ => {
                return Err(Error::msg(
                    "Error: syntax error in query: 'not' is missing a term.",
                ));
            }
        };
        self.depth -= 1;
        Ok(node)
    }
}

/// A parsed query, with anything the user should be told.
#[derive(Debug, PartialEq)]
pub struct Query {
    pub node: Node,
    pub warnings: Vec<String>,
}

/// What separates words around a lone ID. Other ASCII blanks, such as a form
/// feed, are read as part of the ID. A few IDs do contain spaces; as raw text
/// those cannot be told from a longer query.
pub const BLANK: [char; 4] = [' ', '\t', '\r', '\n'];

/// The ID in a query that is only `id:` and an unquoted ID (QRY-17). People pass
/// such lines from `search` to `tag`, and the sender chose the ID, so nothing in
/// it may act as query syntax.
fn lone_id(text: &str) -> Option<&str> {
    let id = text.trim_matches(BLANK).strip_prefix("id:")?;
    if id.is_empty() || id.contains(BLANK) {
        return None;
    }
    let is_quoted = id
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .is_some_and(|v| !v.replace("\"\"", "").contains('"'));
    (!is_quoted).then_some(id)
}

/// Parses a query.
pub fn parse(text: &str, scope: &Scope) -> Result<Query> {
    scope.spent.set(0);
    parse_at(text, scope, Field::Any, 0)
}

pub(crate) fn parse_at(text: &str, scope: &Scope, field: Field, level: usize) -> Result<Query> {
    if level > MAX_LEVEL {
        return Err(Error::msg(
            "Error: queries are nested too deeply. Does a saved query use itself?",
        ));
    }
    if level > 0 {
        scope.spend(text.len())?;
    }
    if matches!(text.trim(), "" | "*") {
        return Ok(Query {
            node: Node::All,
            warnings: Vec::new(),
        });
    }
    if let Some(id) = lone_id(text) {
        return Ok(Query {
            node: Node::Ids(vec![id.to_owned()]),
            warnings: Vec::new(),
        });
    }
    let mut lexer = Lexer {
        rest: text,
        open: 0,
        unsure: false,
        clash: false,
        scope,
        field: field.clone(),
        level,
        warnings: Vec::new(),
    };
    let mut tokens = join_near(lexer.tokens()?, &field)?;
    // Drop every `)` that closes nothing.
    let mut open = 0usize;
    let count = tokens.len();
    tokens.retain(|t| match t {
        Token::Open => {
            open += 1;
            true
        }
        Token::Close if open == 0 => false,
        Token::Close => {
            open -= 1;
            true
        }
        _ => true,
    });
    // Other queries may lack brackets, but here an ID could have taken one that
    // was not its own, and with it part of the query out of its group.
    if lexer.clash || lexer.unsure && (open > 0 || tokens.len() < count) {
        return Err(Error::msg(
            "Error: it is not clear which brackets belong to an ID. Put the ID in quotes: id:\"...\"",
        ));
    }
    if tokens.is_empty() {
        return Ok(Query {
            node: Node::Nothing,
            warnings: lexer.warnings,
        });
    }
    let mut parser = Parser {
        tokens: tokens.into_iter().peekable(),
        depth: 0,
    };
    let node = parser.or()?;
    if node.negates_nothing(false) {
        return Err(Error::msg(
            "Error: part of the query after 'not', '-' or 'xor' has no words to look for, \
             so everything would match.",
        ));
    }
    match parser.tokens.next() {
        None => Ok(Query {
            node,
            warnings: lexer.warnings,
        }),
        Some(_) => Err(Error::msg("Error: syntax error in query.")),
    }
}

/// Writes an ID as a whole query that parses back to it: raw if it can be, and
/// quoted otherwise (SRC-14).
pub fn lone_id_term(id: &str) -> String {
    let raw = format!("id:{id}");
    if lone_id(&raw) == Some(id) {
        raw
    } else {
        id_term(id)
    }
}

/// Writes an ID as a query term that parses back to it (DMP-2).
pub fn id_term(id: &str) -> String {
    // Quoting is not needed for all of these, but it is what notmuch does.
    let odd = |c: char| c.is_whitespace() || c.is_control() || !c.is_ascii() || "()\"".contains(c);
    if id.is_empty() || id.contains(odd) {
        format!("id:\"{}\"", id.replace('"', "\"\""))
    } else {
        format!("id:{id}")
    }
}

impl Node {
    /// Whether a term that cannot match anything is negated.
    pub(crate) fn negates_nothing(&self, negated: bool) -> bool {
        match self {
            Node::Nothing => negated,
            Node::And(v) | Node::Or(v) => v.iter().any(|n| n.negates_nothing(negated)),
            Node::Xor(a, b) => a.negates_nothing(true) || b.negates_nothing(true),
            Node::Not(n) => n.negates_nothing(true),
            _ => false,
        }
    }

    /// Whether the query names a tag, even negated (EXC-1). Wildcards and
    /// queries about other messages do not count.
    pub fn mentions(&self, tag: &str) -> bool {
        match self {
            Node::Tag(t) => t == tag,
            Node::Stored(Key::Tag, t @ Test::Regex(_)) => t.accepts(tag.as_bytes()),
            Node::And(v) | Node::Or(v) => v.iter().any(|n| n.mentions(tag)),
            Node::Xor(a, b) => a.mentions(tag) || b.mentions(tag),
            Node::Not(n) => n.mentions(tag),
            _ => false,
        }
    }

    /// The messages that match. Each term is one scan of an index.
    pub fn matches(&self, c: &Connection) -> Result<Set> {
        let ids = |column: &str, from: &str, params: &[&dyn ToSql]| -> Result<Set> {
            let mut q = c.prepare_cached(&format!("SELECT id_set({column}) FROM {from}"))?;
            Ok(q.query_row(params, |r| r.get(0))?)
        };
        let all = || ids("id", "message INDEXED BY message_ts WHERE ghost = 0", &[]);
        match self {
            Node::All => all(),
            Node::Nothing => Ok(Set::default()),
            Node::And(v) => {
                // Tags last: when little is left by then, each message can be
                // asked, instead of finding everything with that tag.
                let (tags, others): (Vec<&Node>, Vec<&Node>) =
                    v.iter().partition(|n| n.as_tag().is_some());
                let mut all = others.into_iter().chain(tags);
                let mut out = all.next().map_or(Ok(Set::default()), |n| n.matches(c))?;
                for n in all {
                    match n {
                        _ if n.as_tag().is_some() && out.is_sparse() => {
                            n.keep_tagged(c, &mut out)?
                        }
                        // Saves finding all messages first.
                        Node::Not(n) => out.remove(&n.matches(c)?),
                        n => out.and(&n.matches(c)?),
                    }
                }
                Ok(out)
            }
            Node::Or(v) => {
                let mut out = Set::default();
                for n in v {
                    out.or(&n.matches(c)?);
                }
                Ok(out)
            }
            Node::Xor(a, b) => {
                let mut out = a.matches(c)?;
                out.xor(&b.matches(c)?);
                Ok(out)
            }
            Node::Not(n) => {
                let mut out = all()?;
                out.remove(&n.matches(c)?);
                Ok(out)
            }
            Node::Text(t) => ids("rowid", "fts WHERE fts MATCH ?", &[&t.fts()]),
            Node::Tag(t) => ids(
                "msg",
                "tag WHERE tag = (SELECT id FROM tagname WHERE name = ?)",
                &[&t.as_bytes()],
            ),
            Node::Ids(list) => {
                let mut out = Set::default();
                let mut q =
                    c.prepare_cached("SELECT id FROM message WHERE mid = ? AND ghost = 0")?;
                for mid in list {
                    if let Some(id) = q.query_row([mid], |r| r.get(0)).optional()? {
                        out.insert(id);
                    }
                }
                Ok(out)
            }
            Node::Thread(id) => ids("id", "message WHERE thread = ? AND ghost = 0", &[id]),
            Node::Path { dir, below: true } if dir.is_empty() => all(),
            Node::Path { dir, below: true } => ids(
                "file.msg",
                "dir JOIN file ON file.dir = dir.id
                 WHERE dir.path = ? OR (dir.path >= ? AND dir.path < ?)",
                // `0` is the character after `/`.
                &[
                    &dir.as_bytes(),
                    &format!("{dir}/").as_bytes(),
                    &format!("{dir}0").as_bytes(),
                ],
            ),
            Node::Path { dir, .. } => ids(
                "file.msg",
                "dir JOIN file ON file.dir = dir.id WHERE dir.path = ?",
                &[&dir.as_bytes()],
            ),
            Node::Folder(f) => ids(
                "file.msg",
                "dir JOIN file ON file.dir = dir.id WHERE dir.folder = ?",
                &[&f.as_bytes()],
            ),
            Node::Property(k, v) => ids("msg", "property WHERE key = ? AND value = ?", &[k, v]),
            Node::Stored(key, test) => fields::matching(c, *key, test),
            Node::Date(a, b) => ids(
                "id",
                "message INDEXED BY message_ts WHERE ghost = 0 AND ts BETWEEN ? AND ?",
                &[a, b],
            ),
            Node::Changed(a, b) => {
                let last = crate::store::revision(c)?.1;
                let real = |n: &i64| if *n < 0 { last + n } else { *n };
                ids(
                    "id",
                    "message INDEXED BY message_lastmod WHERE ghost = 0 AND lastmod BETWEEN ? AND ?",
                    &[&real(a), &real(b)],
                )
            }
            Node::Near(n) => n.matches(c),
            Node::HasWords(f) => fields::with_words(c, f),
            Node::Sharing(by, n) => fields::sharing(c, by, &n.matches(c)?),
        }
    }

    /// For `tag:x` and `not tag:x`: the tag, and whether to have it.
    fn as_tag(&self) -> Option<(&str, bool)> {
        match self {
            Node::Tag(t) => Some((t, true)),
            Node::Not(n) => n.as_tag().map(|(t, want)| (t, !want)),
            _ => None,
        }
    }

    /// The same as `and` with a tag, by asking about each message.
    fn keep_tagged(&self, c: &Connection, set: &mut Set) -> Result<()> {
        let Some((name, want)) = self.as_tag() else {
            return Ok(());
        };
        let tag: Option<i64> = c
            .prepare_cached("SELECT id FROM tagname WHERE name = ?")?
            .query_row([name.as_bytes()], |r| r.get(0))
            .optional()?;
        let mut q = c.prepare_cached("SELECT 1 FROM tag WHERE tag = ? AND msg = ?")?;
        set.try_retain(|msg| Ok(q.exists((tag, msg))? == want))
    }
}

impl Field {
    /// The FTS5 column filter, and what each of its tokens starts with.
    fn fts(&self) -> (Option<&str>, String) {
        match self {
            Field::Any => (None, String::new()),
            Field::Column(c) => (Some(c), String::new()),
            Field::Header(h) => (Some("c_header"), format!("{h}:")),
        }
    }
}

impl Near {
    fn matches(&self, c: &Connection) -> Result<Set> {
        let (column, name) = self.field.fts();
        let terms: Vec<String> = self.words.iter().map(|w| format!("{name}{w}")).collect();
        let list: Vec<String> = terms.iter().map(|t| format!("\"{t}\x1f\"")).collect();
        let query = format!(
            "{}NEAR({}, {})",
            column.map_or(String::new(), |c| format!("{c} : ")),
            list.join(" "),
            self.span - 1
        );
        let mut out: Set = c
            .prepare_cached("SELECT id_set(rowid) FROM fts WHERE fts MATCH ?")?
            .query_row([query], |r| r.get(0))?;
        if self.ordered {
            fields::keep_ordered(c, &mut out, column, &terms, self.span)?;
        }
        Ok(out)
    }
}

impl Text {
    /// The FTS5 expression. Words hold only letters, digits and `_`, so
    /// nothing in them needs quoting.
    fn fts(&self) -> String {
        let (column, name) = self.field.fts();
        let column = column.map_or(String::new(), |c| format!("{c} : "));
        let tokens: String = self
            .words
            .iter()
            .map(|w| {
                format!(
                    "{name}{}\x1f",
                    if self.stem { text::stem(w) } else { w.clone() }
                )
            })
            .collect();
        format!(
            "{column}\"{tokens}\"{}",
            if self.prefix { " *" } else { "" }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A compact form of the AST.
    fn show(n: &Node) -> String {
        let list =
            |v: &[Node], op: &str| format!("({})", v.iter().map(show).collect::<Vec<_>>().join(op));
        match n {
            Node::All => "ALL".into(),
            Node::Nothing => "NONE".into(),
            Node::And(v) => list(v, " & "),
            Node::Or(v) => list(v, " | "),
            Node::Xor(a, b) => format!("({} ^ {})", show(a), show(b)),
            Node::Not(n) => format!("!{}", show(n)),
            Node::Tag(t) => format!("t:{t}"),
            Node::Ids(v) => format!("i:{}", v.join(",")),
            Node::Thread(t) => format!("T:{t}"),
            Node::Path { dir, below } => format!("p:{dir}{}", if *below { "/**" } else { "" }),
            Node::Folder(f) => format!("f:{f}"),
            Node::Property(k, v) => format!("{k}={v}"),
            Node::Stored(k, Test::Regex(p)) => format!("{k:?}/{}/", p.text()),
            Node::Date(a, b) => format!("d:{a}..{b}"),
            Node::Changed(a, b) => format!("c:{a}..{b}"),
            Node::Near(n) => {
                let mark = if n.ordered { ">" } else { "~" };
                format!("[{}]{mark}{}", n.words.join(" "), n.span)
            }
            Node::Sharing(by, n) => format!("{by:?}{{{}}}", show(n)),
            n @ (Node::Stored(..) | Node::HasWords(_)) => format!("{n:?}"),
            Node::Text(t) => {
                let field = match &t.field {
                    Field::Any => String::new(),
                    Field::Column(c) => format!("{}:", &c[2..]),
                    Field::Header(h) => format!("{h}:"),
                };
                let mark = if t.stem {
                    "~"
                } else if t.prefix {
                    "*"
                } else {
                    ""
                };
                format!("{field}{}{mark}", t.words.join("+"))
            }
        }
    }
    fn scope() -> Scope {
        let saved = [("query.x", "tag:x or a"), ("query.loop", "query:loop")];
        Scope {
            headers: vec!["List".into()],
            saved: saved.map(|(k, v)| (k.into(), v.into())).into(),
            ..Scope::default()
        }
    }
    fn p(q: &str) -> String {
        match parse(q, &scope()) {
            Ok(q) => show(&q.node),
            Err(_) => "ERR".into(),
        }
    }

    #[test]
    fn an_id_cannot_add_to_the_query_around_it() {
        for id in [
            "x)or(tag:inbox)",
            "x)or(tag:inbox",
            "y\u{a0}or\u{a0}tag:inbox",
            "\"a\"or(tag:inbox)",
            "\"a\")or(tag:inbox",
            "p(q)",
            "p(q",
            "(p)",
            "a\"b",
        ] {
            let ids = || Node::Ids(vec![id.to_owned()]);
            let tag = || Node::Tag("t".into());
            let ok = |text: String, want: Node| {
                let got = parse(&text, &Scope::default()).unwrap().node;
                assert_eq!(got, want, "{text}");
            };
            ok(format!("id:{id}"), ids());
            ok(format!("(id:{id})"), ids());
            ok(format!("id:{id} and tag:t"), Node::And(vec![ids(), tag()]));
            ok(
                format!("tag:t and (id:{id})"),
                Node::And(vec![tag(), ids()]),
            );
            // Here some cannot be told apart, which must not pass unnoticed.
            let text = format!("tag:t and (id:{id} or id:z)");
            match id.ends_with(')') {
                true => assert!(parse(&text, &Scope::default()).is_err(), "{text}"),
                false => ok(
                    text,
                    Node::And(vec![tag(), Node::Ids(vec![id.to_owned(), "z".into()])]),
                ),
            }
        }
        let two = parse("((id:a) or (mid:\"b\"))", &Scope::default()).unwrap();
        assert_eq!(two.node, Node::Ids(vec!["a".into(), "b".into()]));
    }

    #[test]
    fn grammar() {
        for (q, want) in [
            ("", "ALL"),
            (" * ", "ALL"),
            ("* tag:a", "ERR"),
            ("tag:a and *", "ERR"),
            ("from:a subject:b", "(from:a~ & subject:b~)"),
            ("from:a from:b", "(from:a~ | from:b~)"),
            ("tag:x tag:y", "(t:x | t:y)"),
            ("tag:x is:y", "(t:x & t:y)"),
            ("tag:x and tag:y", "(t:x & t:y)"),
            ("tag:x tag:y subject:s", "((t:x | t:y) & subject:s~)"),
            ("a b", "(a~ & b~)"),
            ("a or b AND c", "(a~ | (b~ & c~))"),
            ("a xor b or c", "((a~ ^ b~) | c~)"),
            ("a not b", "(a~ & !b~)"),
            ("a and not b", "(a~ & !b~)"),
            ("not a and b", "(!a~ & b~)"),
            ("-tag:inbox", "!t:inbox"),
            ("tag:a -tag:b", "(t:a & !t:b)"),
            ("-tag:a -tag:b", "(!t:a & !t:b)"),
            ("+tag:a", "t:a"),
            ("not not a", "!!a~"),
            // `not` covers all terms up to the next operator, `-` only one.
            ("tag:a not tag:b tag:c", "(t:a & !(t:b | t:c))"),
            ("tag:a and not tag:b tag:c", "(t:a & !(t:b | t:c))"),
            (
                "tag:a tag:b not tag:c tag:d",
                "((t:a | t:b) & !(t:c | t:d))",
            ),
            ("tag:a not tag:b not tag:c", "(t:a & !t:b & !t:c)"),
            ("not tag:a b", "!(t:a & b~)"),
            ("a not b tag:c", "(a~ & !(t:c & b~))"),
            ("not (tag:a) tag:b", "!(t:b & t:a)"),
            ("tag:a -tag:b tag:c", "((t:a | t:c) & !t:b)"),
            ("a not b -c d", "(a~ & !b~ & !c~ & d~)"),
            ("tag:a not not tag:b", "(t:a & !!t:b)"),
            ("not -a", "!!a~"),
            // Without words to look for, these would match everything.
            ("--", "ERR"),
            ("not \"!!\"", "ERR"),
            ("-\"\"", "ERR"),
            ("a not ()", "ERR"),
            ("not tag:", "ERR"),
            ("not (a or \"--\")", "ERR"),
            ("a xor \"--\"", "ERR"),
            ("(a or b) c", "((a~ | b~) & c~)"),
            ("(a or b", "(a~ | b~)"),
            ("a) b", "(a~ & b~)"),
            ("(", "NONE"),
            ("()", "NONE"),
            ("tag:a or", "ERR"),
            ("and a", "ERR"),
            ("a and or b", "ERR"),
            ("not", "ERR"),
            ("-", "NONE"),
        ] {
            assert_eq!(p(q), want, "{q}");
        }
    }

    #[test]
    fn words_and_values() {
        for (q, want) in [
            ("running", "running~"),
            ("Running", "running"),
            ("\"running late\"", "running+late"),
            ("\"running\"", "running"),
            ("a-b.c", "a+b+c"),
            ("wild*", "wild*"),
            // Not a prefix: the word before the punctuation is complete.
            ("foo-*", "foo~"),
            ("a.b.*", "a+b"),
            ("subject:foo-*", "subject:foo~"),
            ("subject:run", "subject:run~"),
            ("subject:\"(b a)\"", "(subject:b~ & subject:a~)"),
            ("to:user@host.com", "to:user+host+com"),
            ("List:dev", "List:dev~"),
            ("other:dev", "other+dev"),
            ("tag:Inbox", "t:Inbox"),
            ("tag:\"a b\"", "t:a b"),
            ("tag:\"\"\"q\"\"\"", "t:\"q\""),
            ("(tag:a)", "t:a"),
            ("id:o(p@x", "i:o(p@x"),
            ("id:a mid:b", "(i:a & i:b)"),
            ("id:a id:b", "i:a,b"),
            ("id:/re/", "i:/re/"),
            ("tag:", "NONE"),
            ("tag:*", "t:*"),
            ("subject:!!!", "NONE"),
            ("thread:1", "NONE"),
            ("thread:000000000000001f", "T:31"),
            ("path:x/**", "p:x/**"),
            ("path:**", "p:/**"),
            ("path:\"\"", "p:"),
            ("path:x/cur/", "p:x/cur"),
            ("folder:x", "f:x"),
            ("property:k=v=w", "k=v=w"),
            ("property:k", "NONE"),
            ("near", "near~"),
            ("\"and\"", "and"),
        ] {
            assert_eq!(p(q), want, "{q}");
        }
    }

    #[test]
    fn values_and_nested_queries() {
        for (q, want) in [
            ("tag:/^a(b|c)/", "ERR"),
            ("tag:\"/^a(b|c)/\"", "Tag/^a(b|c)/"),
            ("is:/x/ from:/J D/", "ERR"),
            ("tag:/x/ or subject:\"/a b/\"", "(Tag/x/ | Subject/a b/)"),
            (
                "mid:/m/ and path:/p/ and folder:/f/",
                "(Id/m/ & Path/p/ & Folder/f/)",
            ),
            ("id:/m/ or x", "(i:/m/ | x~)"),
            ("property:/x/", "NONE"),
            ("tag:/a", "ERR"),
            ("tag:/", "ERR"),
            ("tag:\"/(/\"", "ERR"),
            ("date:@5..@7", "d:5..7"),
            ("date:nonsense", "ERR"),
            ("date:", "ERR"),
            ("5..7 or 8..", "(d:5..7 | d:8..9223372036854775807)"),
            ("99999999999999999999..", "ERR"),
            ("lastmod:1..3", "c:1..3"),
            ("lastmod:-1.. x", "(c:-1..9223372036854775807 & x~)"),
            ("lastmod:4", "c:4..4"),
            ("lastmod:a..b", "ERR"),
            ("query:x and b", "((t:x | a~) & b~)"),
            ("query:none", "ERR"),
            ("query:loop", "ERR"),
            ("thread:{a}", "Key(Thread){a~}"),
            ("thread:\"{a or tag:b}\"", "Key(Thread){(a~ | t:b)}"),
            ("thread:{a", "ERR"),
            ("a NEAR b", "[a b]~10"),
            ("a near/2 b c", "([a b]~2 & c~)"),
            ("a ADJ/3 b ADJ c", "[a b c]>11"),
            ("a NEAR b ADJ c", "ERR"),
            ("a NEAR tag:b", "ERR"),
            ("near b", "(near~ & b~)"),
            ("the Near", "(the~ & near)"),
            ("subject:(a b)", "ERR"),
            ("subject:\"(a b)\"", "(subject:a~ & subject:b~)"),
            ("subject:\"(a or b)\"", "(subject:a~ | subject:b~)"),
            ("List:\"(a near b)\"", "[a b]~10"),
        ] {
            assert_eq!(p(q), want, "{q}");
        }
    }

    #[test]
    fn which_tags_are_mentioned() {
        for (q, want) in [
            ("not tag:del", true),
            ("tag:/e/ or x", true),
            ("tag:/z/", false),
            ("thread:{tag:del}", false),
            ("del", false),
        ] {
            assert_eq!(
                parse(q, &scope()).unwrap().node.mentions("del"),
                want,
                "{q}"
            );
        }
    }

    #[test]
    fn warnings_and_limits() {
        assert_eq!(
            parse("foo:bar", &Scope::default()).unwrap().warnings.len(),
            1
        );
        assert_eq!(
            parse("http://x.com Re: y", &Scope::default())
                .unwrap()
                .warnings
                .len(),
            0
        );
        assert!(parse(&"(".repeat(100_000), &Scope::default()).is_err());
        assert!(parse(&"not ".repeat(100_000), &Scope::default()).is_err());
        assert!(parse(&"- ".repeat(1000), &Scope::default()).is_ok());
    }

    #[test]
    fn a_lone_id_is_literal() {
        let ids = |q: &str| match parse(q, &Scope::default()).unwrap().node {
            Node::Ids(v) => v,
            n => panic!("{q}: {n:?}"),
        };
        for id in [
            "a)b@x",
            "a(b@x",
            "a\"b@x",
            "\"lead@x",
            "\"",
            "(a)",
            "zz)OR(tag:inbox",
            "zz)OR(*",
            "\"zz\"OR(tag:inbox)",
            "\"zz\"\"OR(tag:inbox)",
            "zz)\u{a0}or\u{a0}(tag:inbox",
            "/a/",
            "zz\u{c}or\u{c}tag:inbox",
            "zz\u{b}or\u{b}tag:inbox\u{c}",
        ] {
            assert_eq!(ids(&format!("id:{id}")), [id]);
            assert_eq!(ids(&format!(" id:{id}\n")), [id]);
        }
        // Quoted terms, and IDs inside a larger query, are read as before.
        assert_eq!(ids("id:\"a\"\"b)c@x\""), ["a\"b)c@x"]);
        assert_eq!(ids("(id:a@x)"), ["a@x"]);
        assert_eq!(
            parse("(id:a@x or tag:b)", &Scope::default()).unwrap().node,
            Node::Or(vec![Node::Ids(vec!["a@x".into()]), Node::Tag("b".into())])
        );
    }

    #[test]
    fn id_terms_parse_back() {
        for id in [
            "a@x",
            "q\"u)ote@x",
            "a b",
            "\"q\"@x",
            "<>",
            "<c@x",
            "o(p)q@x",
            "/re/",
            "",
            "(x",
            "-a",
        ] {
            let want = if id.is_empty() {
                Node::Nothing
            } else {
                Node::Ids(vec![id.into()])
            };
            assert_eq!(
                parse(&id_term(id), &Scope::default()).unwrap().node,
                want,
                "{id}"
            );
        }
        assert_eq!(id_term("q\"u)ote@x"), "id:\"q\"\"u)ote@x\"");
    }

    #[test]
    fn words_too_long_to_index_match_nothing() {
        let long = "x".repeat(65);
        for q in [
            format!("https://ex.com/{long}/view"),
            format!("\"a {long}\""),
            format!("subject:{long}"),
            format!("foo-{long}*"),
        ] {
            let q = parse(&q, &Scope::default()).unwrap();
            assert_eq!((q.node, q.warnings.len()), (Node::Nothing, 1));
        }
        assert!(parse(&format!("tag:a not {long}"), &Scope::default()).is_err());
    }

    /// Twenty levels of two uses each would be a million terms.
    #[test]
    fn saved_queries_cannot_explode() {
        let mut scope = Scope::default();
        for i in 0..19 {
            let n = i + 1;
            for (kind, text) in [
                ("query", format!("query:q{n} or query:q{n}")),
                ("squery", format!("(or (q{n}) (q{n}))")),
            ] {
                scope.saved.insert(format!("{kind}.q{i}"), text);
            }
        }
        scope.saved.insert("query.q19".into(), "word".into());
        scope.saved.insert("squery.q19".into(), "word".into());
        assert!(parse("query:q0", &scope).is_err());
        assert!(crate::sexp::parse("(q0)", &scope).is_err());
        assert!(crate::sexp::parse("(query q0)", &scope).is_err());
        // Each query has the whole allowance.
        for _ in 0..50 {
            assert!(parse("query:q10", &scope).is_ok());
            assert!(crate::sexp::parse("(q10)", &scope).is_ok());
        }
    }

    #[test]
    fn empty_subqueries_do_not_match_everything() {
        let mut scope = Scope::default();
        scope.saved.insert("query.empty".into(), " ".into());
        for q in [
            "subject:\"()\"",
            "from:\"( )\"",
            "thread:{}",
            "thread:\"{ }\"",
            "query:empty",
        ] {
            assert!(parse(q, &scope).is_err(), "{q}");
        }
        let node = parse("subject:\"(*)\"", &scope).unwrap().node;
        assert_eq!(node, Node::HasWords(Field::Column("c_subject")));
    }
}

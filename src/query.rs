//! The infix query language (§8): from text to AST to matching messages.
//!
//! Anything this version cannot answer is an error. A silently wrong match is
//! worst with `tag`, so in doubt a term matches nothing rather than everything.

use crate::error::{Error, Result};
use crate::set::Set;
use crate::text::{self, Word};
use rusqlite::{Connection, OptionalExtension, ToSql};

/// Nesting allowed in a query, so that parsing cannot exhaust the stack.
const MAX_DEPTH: usize = 200;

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
    Path { dir: String, below: bool },
    Folder(String),
    Property(String, String),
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
    /// A term, with the prefix it was written with.
    Term(Option<String>, Node),
}

struct Lexer<'a> {
    rest: &'a str,
    headers: &'a [String],
    warnings: Vec<String>,
}

fn unsupported(what: &str) -> Error {
    Error::msg(format!("Error: {what} is not supported yet."))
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

/// Finds `text`, as a phrase if it has several words.
fn text_node(field: Field, text: &str, is_quoted: bool) -> Node {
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

fn is_regex(v: &str) -> bool {
    v.len() > 1 && v.starts_with('/') && v.ends_with('/')
}

impl Lexer<'_> {
    /// Like [`text_node`], and says so if there is nothing to look for.
    fn text(&mut self, field: Field, text: &str, is_quoted: bool) -> Node {
        let node = text_node(field, text, is_quoted);
        if node == Node::Nothing && !text.is_empty() {
            self.warnings.push(format!(
                "Warning: '{}' matches nothing, because it has no words or one that is too long.",
                crate::search::sanitize(text)
            ));
        }
        node
    }

    fn field(&self, prefix: &str) -> Option<Field> {
        Some(match prefix {
            "body" => Field::Column("c_body"),
            "from" => Field::Column("c_from"),
            "to" => Field::Column("c_to"),
            "subject" => Field::Column("c_subject"),
            "attachment" => Field::Column("c_attachment"),
            "mimetype" => Field::Column("c_mimetype"),
            p if self.headers.iter().any(|h| h == p) => Field::Header(p.to_owned()),
            _ => return None,
        })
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
                '(' => out.push(Token::Open),
                ')' => out.push(Token::Close),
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
                    let node = self.text(Field::Any, &phrase, true);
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
        for op in ["near", "adj"] {
            let distance = lower
                .strip_prefix(op)
                .map(|r| r.strip_prefix('/').unwrap_or(r));
            // Only upper case, as `near` is also an ordinary word.
            if distance.is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()))
                && word.starts_with(char::is_uppercase)
            {
                return Err(unsupported(&op.to_uppercase()));
            }
        }
        if let Some((a, b)) = word.split_once("..")
            && (a.len() + b.len() > 0)
            && a.bytes().chain(b.bytes()).all(|b| b.is_ascii_digit())
        {
            return Err(unsupported("a timestamp range"));
        }
        Ok(Token::Term(None, self.text(Field::Any, word, false)))
    }

    /// Reads the value of a known prefix, or returns `None`.
    fn prefixed(&mut self, name: &str, after: &str) -> Result<Option<Node>> {
        let known = [
            "tag", "is", "id", "mid", "thread", "path", "folder", "property", "query", "sexp",
            "date", "lastmod",
        ];
        let field = self.field(name);
        if field.is_none() && !known.contains(&name) {
            return Ok(None);
        }
        if matches!(name, "query" | "sexp" | "date" | "lastmod") {
            return Err(unsupported(&format!("'{name}:'")));
        }
        // `self.rest` outlives this call, so take the value from it.
        self.rest = &self.rest[self.rest.len() - after.len()..];
        let is_quoted = self.rest.starts_with('"');
        let value = if is_quoted {
            self.rest = &self.rest[1..];
            quoted(&mut self.rest)
        } else if self.rest.starts_with('(') && !matches!(name, "id" | "mid") {
            return Err(Error::msg(format!(
                "Error: write {name}:\"(...)\" with quotes to group words."
            )));
        } else if field.is_some() && !is_regex_start(self.rest) {
            take(&mut self.rest, |c| c.is_whitespace() || "()\"".contains(c)).to_owned()
        } else {
            take(&mut self.rest, |c| c.is_whitespace() || c == ')').to_owned()
        };
        let regexes = matches!(
            name,
            "tag" | "is" | "mid" | "from" | "subject" | "path" | "folder" | "property"
        );
        if regexes && is_regex(&value) {
            return Err(unsupported("a regular expression"));
        }
        if let Some(field) = field {
            return Ok(Some(self.text_value(field, &value, is_quoted)?));
        }
        let trimmed = value.strip_suffix('/').unwrap_or(&value);
        Ok(Some(match name {
            "path" => match trimmed.strip_suffix("**") {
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
            },
            "folder" => Node::Folder(trimmed.to_owned()),
            _ if value.is_empty() => Node::Nothing,
            "tag" | "is" => Node::Tag(value),
            "id" | "mid" => Node::Ids(vec![value]),
            "thread" if value.starts_with('{') => return Err(unsupported("'thread:{...}'")),
            "thread" => {
                let ok = value.len() == 16
                    && value
                        .bytes()
                        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                match i64::from_str_radix(&value, 16) {
                    Ok(id) if ok => Node::Thread(id),
                    _ => Node::Nothing,
                }
            }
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
        if inner.contains(['(', ')', '"', ':']) {
            return Err(unsupported("a nested query inside a prefix"));
        }
        let mut all = Vec::new();
        for w in inner.split_whitespace() {
            if ["and", "or", "not", "xor"].contains(&w.to_ascii_lowercase().as_str()) {
                return Err(unsupported("an operator inside a prefix"));
            }
            all.push(self.text(field.clone(), w, false));
        }
        Ok(join(all, true))
    }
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

/// Parses a query. `headers` are the user-defined prefixes.
pub fn parse(text: &str, headers: &[String]) -> Result<Query> {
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
        headers,
        warnings: Vec::new(),
    };
    let mut tokens = lexer.tokens()?;
    // Drop every `)` that closes nothing.
    let mut open = 0usize;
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
    fn negates_nothing(&self, negated: bool) -> bool {
        match self {
            Node::Nothing => negated,
            Node::And(v) | Node::Or(v) => v.iter().any(|n| n.negates_nothing(negated)),
            Node::Xor(a, b) => a.negates_nothing(true) || b.negates_nothing(true),
            Node::Not(n) => n.negates_nothing(true),
            _ => false,
        }
    }

    /// Tags named anywhere in the query, even negated (EXC-1).
    pub fn mentioned_tags<'a>(&'a self, out: &mut Vec<&'a str>) {
        match self {
            Node::Tag(t) => out.push(t),
            Node::And(v) | Node::Or(v) => v.iter().for_each(|n| n.mentioned_tags(out)),
            Node::Xor(a, b) => [a, b].iter().for_each(|n| n.mentioned_tags(out)),
            Node::Not(n) => n.mentioned_tags(out),
            _ => {}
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

impl Text {
    /// The FTS5 expression. Words hold only letters, digits and `_`, so
    /// nothing in them needs quoting.
    fn fts(&self) -> String {
        let (column, name) = match &self.field {
            Field::Any => (String::new(), String::new()),
            Field::Column(c) => (format!("{c} : "), String::new()),
            Field::Header(h) => ("c_header : ".to_owned(), format!("{h}:")),
        };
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
    fn p(q: &str) -> String {
        match parse(q, &["List".into()]) {
            Ok(q) => show(&q.node),
            Err(_) => "ERR".into(),
        }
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
    fn unsupported_is_an_error() {
        for q in [
            "date:today",
            "lastmod:1..2",
            "1..2",
            "..5",
            "tag:/re/",
            "from:/re/",
            "subject:\"/a b/\"",
            "path:/x/",
            "folder:/x/",
            "mid:/x/",
            "thread:{a}",
            "thread:\"{a b}\"",
            "query:x",
            "sexp:x",
            "a NEAR b",
            "a ADJ/3 b",
            "subject:(a b)",
            "subject:\"(a or b)\"",
        ] {
            assert_eq!(p(q), "ERR", "{q}");
        }
    }

    #[test]
    fn warnings_and_limits() {
        assert_eq!(parse("foo:bar", &[]).unwrap().warnings.len(), 1);
        assert_eq!(parse("http://x.com Re: y", &[]).unwrap().warnings.len(), 0);
        assert!(parse(&"(".repeat(100_000), &[]).is_err());
        assert!(parse(&"not ".repeat(100_000), &[]).is_err());
        assert!(parse(&"- ".repeat(1000), &[]).is_ok());
    }

    #[test]
    fn a_lone_id_is_literal() {
        let ids = |q: &str| match parse(q, &[]).unwrap().node {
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
            parse("(id:a@x or tag:b)", &[]).unwrap().node,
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
            assert_eq!(parse(&id_term(id), &[]).unwrap().node, want, "{id}");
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
            let q = parse(&q, &[]).unwrap();
            assert_eq!((q.node, q.warnings.len()), (Node::Nothing, 1));
        }
        assert!(parse(&format!("tag:a not {long}"), &[]).is_err());
    }
}

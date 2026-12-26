//! S-expression queries (§8.7).

use crate::error::{Error, Result};
use crate::fields::{self, By, Key, Pattern, Test};
use crate::query::{Field, Node, Query, Scope, Text, changed, path_node, saved_query, text_field};
use crate::{query, text, when};

const MAX_DEPTH: usize = 100;
/// Macros can multiply their arguments, so bound the result too.
const MAX_SIZE: usize = 100_000;
const MAX_LEVEL: usize = 20;

#[derive(Debug, Clone, PartialEq)]
enum Expr {
    Atom { text: String, quoted: bool },
    List(Vec<Expr>),
}

fn bad(what: impl std::fmt::Display) -> Error {
    Error::msg(format!("Error: syntax error in query: {what}"))
}

/// Parses one s-expression query.
pub fn parse(text: &str, scope: &Scope) -> Result<Query> {
    let node = if text.trim().is_empty() {
        Node::All
    } else {
        parse_at(text, scope, 0)?
    };
    Ok(Query {
        node,
        warnings: Vec::new(),
    })
}

pub(crate) fn parse_at(text: &str, scope: &Scope, level: usize) -> Result<Node> {
    let e = read(text)?;
    let node = Eval {
        scope,
        level,
        size: std::cell::Cell::new(0),
    }
    .query(&e, None)?;
    if node.negates_nothing(false) {
        return Err(Error::msg(
            "Error: 'not' has nothing to look for, so everything would match.",
        ));
    }
    Ok(node)
}

fn read(text: &str) -> Result<Expr> {
    let mut rest = text;
    let e = read_one(&mut rest, 0)?;
    if !rest.trim_start().is_empty() {
        // Ignored by notmuch, so part of a query could be lost (SXP-6).
        return Err(bad(format_args!(
            "unexpected '{}' after the expression",
            query::shown(rest.trim_start())
        )));
    }
    Ok(e)
}

fn read_one(rest: &mut &str, depth: usize) -> Result<Expr> {
    if depth > MAX_DEPTH {
        return Err(bad("nested too deeply"));
    }
    *rest = rest.trim_start();
    let Some(c) = rest.chars().next() else {
        return Err(bad("a ')' or a term is missing"));
    };
    match c {
        '(' => {
            *rest = &rest[1..];
            let mut items = Vec::new();
            loop {
                *rest = rest.trim_start();
                if let Some(r) = rest.strip_prefix(')') {
                    *rest = r;
                    return Ok(Expr::List(items));
                }
                items.push(read_one(rest, depth + 1)?);
            }
        }
        ')' => Err(bad("unexpected ')'")),
        '"' => {
            let mut out = String::new();
            let mut chars = rest[1..].char_indices();
            while let Some((i, c)) = chars.next() {
                match c {
                    '"' => {
                        *rest = &rest[i + 2..];
                        return Ok(Expr::Atom {
                            text: out,
                            quoted: true,
                        });
                    }
                    '\\' => match chars.next() {
                        Some((_, 'n')) => out.push('\n'),
                        Some((_, 't')) => out.push('\t'),
                        Some((_, c)) => out.push(c),
                        None => break,
                    },
                    c => out.push(c),
                }
            }
            Err(bad("a '\"' is missing"))
        }
        _ => {
            let n = rest
                .find(|c: char| c.is_whitespace() || "()\"".contains(c))
                .unwrap_or(rest.len());
            let (word, tail) = rest.split_at(n);
            *rest = tail;
            Ok(Expr::Atom {
                text: word.to_owned(),
                quoted: false,
            })
        }
    }
}

/// How a field holds its values.
#[derive(Clone)]
enum Kind {
    Words(Field),
    Whole(Key),
}

#[derive(Clone)]
struct Of<'a> {
    name: &'a str,
    kind: Kind,
    /// Several arguments: all must match, or any.
    all: bool,
    matching: bool,
    wild: bool,
    regex: Option<Key>,
}

fn field<'a>(name: &'a str, scope: &Scope) -> Option<Of<'a>> {
    let whole = |key, all, matching| Of {
        name,
        kind: Kind::Whole(key),
        all,
        matching,
        wild: true,
        regex: Some(key),
    };
    Some(match name {
        "tag" | "is" => whole(Key::Tag, true, true),
        "id" | "mid" => whole(Key::Id, false, false),
        "path" => whole(Key::Path, false, false),
        "folder" => whole(Key::Folder, false, true),
        "property" => whole(Key::Property, true, true),
        "thread" => whole(Key::Thread, false, true),
        _ => {
            let words = text_field(name, scope)?;
            let is_header = matches!(words, Field::Header(_));
            Of {
                name,
                kind: Kind::Words(words),
                all: name != "mimetype",
                matching: !is_header && name != "body",
                wild: name != "body",
                regex: match name {
                    "from" => Some(Key::From),
                    "subject" => Some(Key::Subject),
                    _ => None,
                },
            }
        }
    })
}

struct Eval<'a> {
    scope: &'a Scope,
    level: usize,
    size: std::cell::Cell<usize>,
}

impl Eval<'_> {
    fn query(&self, e: &Expr, of: Option<&Of>) -> Result<Node> {
        self.size.set(self.size.get() + 1);
        if self.size.get() > MAX_SIZE {
            return Err(bad("the query is too large"));
        }
        let items = match e {
            Expr::Atom { text, quoted } => return self.atom(text, *quoted, of),
            Expr::List(items) => items,
        };
        let Some((head, args)) = items.split_first() else {
            return Ok(Node::All);
        };
        let Expr::Atom { text: head, .. } = head else {
            return Err(bad("an expression must start with a name"));
        };
        let many = |all: bool| -> Result<Node> { self.join(args, of, all) };
        let head = head.as_str();
        match head {
            "and" => return many(true),
            "or" => return many(false),
            "not" => {
                let mut none = Vec::new();
                for a in args {
                    none.push(Node::Not(Box::new(self.query(a, of)?)));
                }
                return Ok(match none.len() {
                    0 => Node::All,
                    1 => none.remove(0),
                    _ => Node::And(none),
                });
            }
            "starts-with" => return self.starts(self.one(head, args)?, of),
            "regex" | "rx" => {
                let key = of.and_then(|f| f.regex).ok_or_else(|| {
                    bad(format_args!(
                        "'{}' does not support regular expressions",
                        of.map_or("a word without a field", |f| f.name)
                    ))
                })?;
                let p = Pattern::new(self.one(head, args)?)?;
                return Ok(Node::Stored(key, Test::Regex(p)));
            }
            "matching" | "of" => {
                let f = of.filter(|f| f.matching).ok_or_else(|| {
                    bad(format_args!(
                        "'{head}' is not possible in {}",
                        of.map_or("this place", |f| f.name)
                    ))
                })?;
                let by = match &f.kind {
                    Kind::Words(w) => By::Words(w.clone()),
                    Kind::Whole(k) => By::Key(*k),
                };
                let inner = self.join(args, None, true)?;
                return Ok(Node::Sharing(by, Box::new(inner)));
            }
            _ => {}
        }
        if let Some(of) = of {
            return Err(bad(format_args!("'{head}' inside '{}'", of.name)));
        }
        match head {
            "infix" => {
                let text = self.one(head, args)?;
                let q = query::parse_at(text, self.scope, Field::Any, self.level + 1)?;
                return Ok(q.node);
            }
            "query" => {
                let text = saved_query(self.scope, self.one(head, args)?)?;
                let q = query::parse_at(text, self.scope, Field::Any, self.level + 1)?;
                return Ok(q.node);
            }
            "date" | "lastmod" => {
                let bound = |e: &Expr| match e {
                    Expr::Atom {
                        text,
                        quoted: false,
                    } if text == "*" => Ok(String::new()),
                    Expr::Atom { text, .. } => Ok(text.clone()),
                    Expr::List(_) => Err(bad(format_args!("'{head}' takes one or two values"))),
                };
                let args: Vec<String> = args.iter().map(bound).collect::<Result<_>>()?;
                let (a, b) = match args.as_slice() {
                    [] => return Ok(Node::All),
                    [a] => (a, a),
                    [a, b] => (a, b),
                    _ => return Err(bad(format_args!("'{head}' takes one or two values"))),
                };
                if head == "lastmod" {
                    return changed(a, b);
                }
                let (a, b) = when::range(&format!("{a}..{b}"), self.scope.now)?;
                return Ok(Node::Date(a, b));
            }
            _ => {}
        }
        if let Some(f) = field(head, self.scope) {
            return self.join(args, Some(&f), f.all);
        }
        self.saved(head, args)
    }

    fn join(&self, args: &[Expr], of: Option<&Of>, all: bool) -> Result<Node> {
        let mut nodes = Vec::new();
        for a in args {
            nodes.push(self.query(a, of)?);
        }
        Ok(match (nodes.len(), all) {
            (0, true) => Node::All,
            (0, false) => Node::Nothing,
            (1, _) => nodes.remove(0),
            (_, true) => Node::And(nodes),
            (_, false) => Node::Or(nodes),
        })
    }

    fn one<'e>(&self, head: &str, args: &'e [Expr]) -> Result<&'e str> {
        match args {
            [Expr::Atom { text, .. }] => Ok(text),
            _ => Err(bad(format_args!("'{head}' takes one value"))),
        }
    }

    fn atom(&self, text: &str, quoted: bool, of: Option<&Of>) -> Result<Node> {
        if text.starts_with(',') && !quoted {
            return Err(bad(format_args!(
                "undefined parameter '{}'",
                query::shown(text)
            )));
        }
        let any = text == "*" && !quoted;
        let field = match of {
            None => Field::Any,
            Some(f) if any && !f.wild => {
                return Err(bad(format_args!("'{}' does not support wildcards", f.name)));
            }
            Some(f) => match &f.kind {
                Kind::Words(w) => w.clone(),
                Kind::Whole(key) if any => return Ok(Node::Stored(*key, Test::Any)),
                Kind::Whole(key) => {
                    return Ok(match key {
                        Key::Tag => Node::Tag(text.to_owned()),
                        Key::Id => Node::Ids(vec![text.to_owned()]),
                        Key::Path => path_node(text),
                        Key::Folder => {
                            Node::Folder(text.strip_suffix('/').unwrap_or(text).to_owned())
                        }
                        Key::Property => match text.split_once('=') {
                            Some((k, v)) => Node::Property(k.to_owned(), v.to_owned()),
                            None => Node::Nothing,
                        },
                        Key::Thread => fields::thread_id(text).map_or(Node::Nothing, Node::Thread),
                        Key::From | Key::Subject => unreachable!("these hold words"),
                    });
                }
            },
        };
        if any {
            return Ok(Node::HasWords(field));
        }
        Ok(words(field, text, !quoted, false))
    }

    fn starts(&self, text: &str, of: Option<&Of>) -> Result<Node> {
        match of {
            None => Ok(words(Field::Any, text, false, true)),
            Some(f) if !f.wild => Err(bad(format_args!("'{}' does not support wildcards", f.name))),
            Some(f) => Ok(match &f.kind {
                Kind::Words(w) => words(w.clone(), text, false, true),
                Kind::Whole(key) => Node::Stored(*key, Test::Starts(text.to_owned())),
            }),
        }
    }

    /// A saved query, which can be a macro.
    fn saved(&self, name: &str, args: &[Expr]) -> Result<Node> {
        let Some(text) = self.scope.saved.get(&format!("squery.{name}")) else {
            return Err(bad(format_args!("unknown prefix '{}'", query::shown(name))));
        };
        if self.level >= MAX_LEVEL {
            return Err(bad(
                "saved queries are nested too deeply; does one use itself?",
            ));
        }
        let mut body = read(text)?;
        if let Expr::List(items) = &body
            && matches!(items.first(), Some(Expr::Atom { text, .. }) if text == "macro")
        {
            let [_, Expr::List(names), inner] = items.as_slice() else {
                return Err(bad(format_args!(
                    "macro '{name}' needs parameters and a body"
                )));
            };
            if names.len() != args.len() {
                return Err(bad(format_args!(
                    "macro '{name}' takes {} values, not {}",
                    names.len(),
                    args.len()
                )));
            }
            let mut size = 0;
            body = fill(inner, names, args, &mut size)?;
        } else if !args.is_empty() {
            return Err(bad(format_args!(
                "'{name}' is not a macro and takes no values"
            )));
        }
        let inner = Eval {
            scope: self.scope,
            level: self.level + 1,
            size: self.size.clone(),
        };
        let node = inner.query(&body, None);
        self.size.set(inner.size.get());
        node
    }
}

/// Puts the arguments of a macro in the place of its `,name`s.
fn fill(e: &Expr, names: &[Expr], args: &[Expr], size: &mut usize) -> Result<Expr> {
    fn count(e: &Expr) -> usize {
        match e {
            Expr::Atom { .. } => 1,
            Expr::List(v) => 1 + v.iter().map(count).sum::<usize>(),
        }
    }
    let new = match e {
        Expr::Atom {
            text,
            quoted: false,
        } if text.starts_with(',') => {
            let at = names
                .iter()
                .position(|n| matches!(n, Expr::Atom { text: n, .. } if *n == text[1..]));
            let at = at
                .ok_or_else(|| bad(format_args!("undefined parameter '{}'", query::shown(text))))?;
            args[at].clone()
        }
        Expr::Atom { .. } => e.clone(),
        Expr::List(items) => {
            return items
                .iter()
                .map(|i| fill(i, names, args, size))
                .collect::<Result<_>>()
                .map(Expr::List);
        }
    };
    *size += count(&new);
    if *size > MAX_SIZE {
        return Err(bad("the query is too large"));
    }
    Ok(new)
}

fn words(field: Field, value: &str, stem: bool, prefix: bool) -> Node {
    let words = text::words(value).unwrap_or_default();
    if words.is_empty() {
        return Node::Nothing;
    }
    Node::Text(Text {
        field,
        stem: stem && words.len() == 1,
        prefix,
        words: words.into_iter().map(|w| w.text).collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> Scope {
        let saved = [
            ("query.q", "tag:q"),
            ("squery.plain", "(tag a)"),
            (
                "squery.TagSubject",
                "(macro (tagname subj) (and (tag ,tagname) (subject ,subj)))",
            ),
            (
                "squery.Outer",
                "(macro (x) (or (TagSubject ,x foo) (tag (rx ,x))))",
            ),
            ("squery.loop", "(or (loop) a)"),
            (
                "squery.big",
                "(macro (x) (big2 (or ,x ,x ,x ,x ,x ,x ,x ,x)))",
            ),
            (
                "squery.big2",
                "(macro (x) (big (or ,x ,x ,x ,x ,x ,x ,x ,x)))",
            ),
        ];
        Scope {
            headers: vec!["List".into()],
            saved: saved.map(|(k, v)| (k.into(), v.into())).into(),
            ..Scope::default()
        }
    }

    /// The same query in the infix language.
    #[test]
    fn same_as_infix() {
        let s = scope();
        for (sexp, infix) in [
            ("()", "*"),
            ("(and)", "*"),
            ("(tag a b)", "tag:a and tag:b"),
            ("(is a)", "is:a"),
            ("(id a@x b@x)", "(id:a@x) or tag:none"),
            ("(tag \"a b\")", "tag:\"a b\""),
            ("foo", "foo"),
            ("Foo", "foo"),
            ("\"foo\"", "\"foo\""),
            ("foo-bar", "\"foo bar\""),
            (
                "(subject foo \"bar baz\")",
                "subject:foo and subject:\"bar baz\"",
            ),
            (
                "(subject (or foo (not bar)))",
                "subject:foo or not subject:bar",
            ),
            ("(from (rx \"a b\"))", "from:\"/a b/\""),
            ("(tag (regex a))", "tag:/a/"),
            ("(path \"a/**\")", "path:a/**"),
            ("(folder a \"\")", "folder:a or folder:\"\""),
            ("(property k=v)", "property:k=v"),
            ("(thread 0000000000000001)", "thread:0000000000000001"),
            ("(thread (of a b))", "thread:\"{a b}\""),
            ("(lastmod 1 3)", "lastmod:1..3"),
            ("(lastmod -1 *)", "lastmod:-1.."),
            ("(date @5 \"\")", "5.."),
            ("(infix \"tag:a or b\")", "tag:a or b"),
            ("(and (query q) x)", "tag:q and x"),
            ("(plain)", "tag:a"),
            ("(List foo)", "List:foo"),
            (
                "(TagSubject inbox maildir)",
                "tag:inbox and subject:maildir",
            ),
            ("(Outer z)", "(tag:z and subject:foo) or tag:/z/"),
            ("(starts-with fo)", "fo*"),
        ] {
            let mut want = query::parse(infix, &s).unwrap().node;
            if sexp.starts_with("(id a") {
                let id = |i: &str| Node::Ids(vec![i.into()]);
                want = Node::Or(vec![id("a@x"), id("b@x")]);
            }
            assert_eq!(parse(sexp, &s).unwrap().node, want, "{sexp}");
        }
        assert_eq!(parse("(or)", &s).unwrap().node, Node::Nothing);
        assert_eq!(parse("(id)", &s).unwrap().node, Node::Nothing);
        let every = |f| Node::HasWords(f);
        assert_eq!(parse("*", &s).unwrap().node, every(Field::Any));
        assert_eq!(
            parse("(subject *)", &s).unwrap().node,
            every(Field::Column("c_subject"))
        );
    }

    #[test]
    fn mistakes_are_errors() {
        let deep = "(and ".repeat(100_000);
        for q in [
            "(",
            ")",
            "(tag a) (tag b)",
            "(bogus x)",
            "(xor a b)",
            "((tag a))",
            "\"open",
            "(tag \"a",
            "(body *)",
            "(body (rx a))",
            "(to (rx a))",
            "(rx a)",
            "(tag (rx \"(\"))",
            "(tag (subject a))",
            "(matching a)",
            "(id (of a))",
            "(date a b c)",
            "(date nonsense)",
            "(starts-with)",
            "(query none)",
            "(loop)",
            "(big a)",
            "(TagSubject a)",
            "(plain a)",
            "(tag ,x)",
            "(not (subject \"--\"))",
            deep.as_str(),
        ] {
            assert!(parse(q, &scope()).is_err(), "{:.40}", q);
        }
    }
}

//! Structured output. JSON and s-expressions come from one value (ARC-4).

use std::io::{self, Write};

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Str(String),
    List(Vec<Value>),
    Map(Vec<(&'static str, Value)>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Json,
    Sexp,
}

impl From<&str> for Value {
    fn from(s: &str) -> Self {
        Value::Str(s.to_owned())
    }
}

fn string(s: &str, format: Format, out: &mut dyn Write) -> io::Result<()> {
    out.write_all(b"\"")?;
    let mut from = 0;
    for (i, b) in s.bytes().enumerate() {
        let escape = match (b, format) {
            (b'"', _) => "\\\"",
            (b'\\', _) => "\\\\",
            (b'\n', Format::Json) => "\\n",
            (b'\r', Format::Json) => "\\r",
            (b'\t', Format::Json) => "\\t",
            (0x08, Format::Json) => "\\b",
            (0x0c, Format::Json) => "\\f",
            (0..0x20, Format::Json) => "",
            _ => continue,
        };
        out.write_all(&s.as_bytes()[from..i])?;
        if escape.is_empty() {
            write!(out, "\\u{b:04x}")?;
        } else {
            out.write_all(escape.as_bytes())?;
        }
        from = i + 1;
    }
    out.write_all(&s.as_bytes()[from..])?;
    out.write_all(b"\"")
}

pub fn write(v: &Value, format: Format, out: &mut dyn Write) -> io::Result<()> {
    let json = format == Format::Json;
    match v {
        Value::Null => out.write_all(if json { b"null" } else { b"nil" }),
        Value::Int(n) => write!(out, "{n}"),
        Value::Str(s) => string(s, format, out),
        Value::List(items) => {
            out.write_all(if json { b"[" } else { b"(" })?;
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.write_all(if json { b", " } else { b" " })?;
                }
                write(item, format, out)?;
            }
            out.write_all(if json { b"]" } else { b")" })
        }
        Value::Map(entries) => {
            out.write_all(if json { b"{" } else { b"(" })?;
            for (i, (key, value)) in entries.iter().enumerate() {
                if i > 0 {
                    out.write_all(if json { b", " } else { b" " })?;
                }
                if json {
                    write!(out, "\"{key}\": ")?;
                } else {
                    write!(out, ":{key} ")?;
                }
                write(value, format, out)?;
            }
            out.write_all(if json { b"}" } else { b")" })
        }
    }
}

/// Writes a list one item at a time, so that results appear as they are found.
pub struct ListWriter<'a> {
    out: &'a mut dyn Write,
    format: Format,
    started: bool,
}

impl<'a> ListWriter<'a> {
    pub fn new(out: &'a mut dyn Write, format: Format) -> Self {
        ListWriter {
            out,
            format,
            started: false,
        }
    }

    pub fn item(&mut self, v: &Value) -> io::Result<()> {
        let json = self.format == Format::Json;
        self.out.write_all(match (self.started, json) {
            (false, true) => b"[",
            (false, false) => b"(",
            (true, true) => b",\n",
            (true, false) => b"\n",
        })?;
        self.started = true;
        write(v, self.format, self.out)
    }

    pub fn finish(self) -> io::Result<()> {
        let json = self.format == Format::Json;
        if !self.started {
            self.out.write_all(if json { b"[" } else { b"(" })?;
        }
        self.out.write_all(if json { b"]\n" } else { b")\n" })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_formats() {
        let v = Value::Map(vec![
            ("a", Value::List(vec!["q\"\\\n\u{1}é".into(), Value::Null])),
            ("b", Value::Int(-1)),
        ]);
        let show = |f| {
            let mut out = Vec::new();
            write(&v, f, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            show(Format::Json),
            "{\"a\": [\"q\\\"\\\\\\n\\u0001é\", null], \"b\": -1}"
        );
        assert_eq!(show(Format::Sexp), "(:a (\"q\\\"\\\\\n\u{1}é\" nil) :b -1)");
    }

    #[test]
    fn lists() {
        let show = |n: usize| {
            let mut out = Vec::new();
            let mut w = ListWriter::new(&mut out, Format::Json);
            (0..n).for_each(|_| w.item(&Value::Int(1)).unwrap());
            w.finish().unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!([show(0), show(2)], ["[]\n", "[1,\n1]\n"]);
    }
}

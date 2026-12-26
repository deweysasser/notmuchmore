//! Commands and their options (§11).

use notmuchmore::address::{self, Dedup};
use notmuchmore::config::{Config, Env, write_atomically};
use notmuchmore::dump::{self, Include, RestoreOptions};
use notmuchmore::emit::{Format, ListWriter};
use notmuchmore::error::{Error, Result};
use notmuchmore::new::{self, NewOptions, Report};
use notmuchmore::query::{self, Node, Scope};
use notmuchmore::render::Body;
use notmuchmore::reply;
use notmuchmore::search::{Exclude, Search, Window, thread_name};
use notmuchmore::sexp;
use notmuchmore::show::{self, Shower};
use notmuchmore::store::{self, FilePath, Store};
use notmuchmore::tagop::{self, Change, TagOp};
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, BufWriter, IsTerminal, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const USAGE: &str = "\
Usage: notmuchmore [--config=FILE] [--uuid=ID] <command> [options] [--] [terms]

Commands:
  new        Find and index new, moved and deleted mail
  search     List threads, messages, files or tags that match
  show       Show messages, or parts of them
  address    List senders or recipients
  reply      Write a template for an answer
  count      Count matches
  tag        Add and remove tags
  dump       Write tags, properties and settings as text
  restore    Read what dump wrote (notmuch's dumps too)
  config     Show or change settings

Most of notmuch's options work. See docs/ for what is not there yet.";

/// Options of one command: `takes` lists those with a value.
struct Options {
    values: Vec<(String, OsString)>,
    rest: Vec<OsString>,
}

impl Options {
    /// Reads `--name=value`, `--name:value`, `--name value`, `--flag`,
    /// `--flag=bool` and `--no-flag`, up to the first other word (CLI-1).
    fn parse(args: &[OsString], takes: &[&str], flags: &[&str]) -> Result<Options> {
        let mut values: Vec<(String, OsString)> = Vec::new();
        let mut args = args.iter();
        let mut rest = Vec::new();
        while let Some(arg) = args.next() {
            let bytes = arg.as_bytes();
            if bytes == b"--" {
                break;
            }
            let Some(body) = bytes.strip_prefix(b"--") else {
                rest.push(arg.clone());
                break;
            };
            let split = body.iter().position(|b| matches!(b, b'=' | b':'));
            let name = String::from_utf8_lossy(&body[..split.unwrap_or(body.len())]).into_owned();
            let given = split.map(|n| OsStr::from_bytes(&body[n + 1..]).to_owned());
            let unknown = || Error::msg(format!("Unrecognized option: --{name}"));
            if takes.contains(&name.as_str()) {
                let value = given.or_else(|| args.next().cloned());
                values.push((
                    name.clone(),
                    value.ok_or_else(|| Error::msg(format!("Option --{name} needs a value.")))?,
                ));
            } else if flags.contains(&name.as_str()) {
                let value = given.unwrap_or("true".into());
                if value != "true" && value != "false" {
                    return Err(Error::msg(format!(
                        "Option --{name} must be true or false."
                    )));
                }
                values.push((name, value));
            } else if let Some(flag) = name
                .strip_prefix("no-")
                .filter(|f| flags.contains(f) && given.is_none())
            {
                values.push((flag.to_owned(), "false".into()));
            } else {
                return Err(unknown());
            }
        }
        rest.extend(args.cloned());
        Ok(Options { values, rest })
    }

    fn get(&self, name: &str) -> Option<&OsStr> {
        self.values
            .iter()
            .rev()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_os_str())
    }
    fn text(&self, name: &str) -> Option<String> {
        self.get(name).map(|v| v.to_string_lossy().into_owned())
    }
    fn all(&self, name: &str) -> Vec<String> {
        self.values
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.to_string_lossy().into_owned())
            .collect()
    }
    fn flag(&self, name: &str, default: bool) -> bool {
        self.get(name).map_or(default, |v| v == "true")
    }
    fn number(&self, name: &str) -> Result<Option<i64>> {
        self.text(name)
            .map(|v| {
                v.parse()
                    .map_err(|_| Error::msg(format!("Option --{name} needs a number, not '{v}'.")))
            })
            .transpose()
    }
    fn choice<T: Copy>(&self, name: &str, choices: &[(&str, T)], default: T) -> Result<T> {
        let Some(v) = self.text(name) else {
            return Ok(default);
        };
        let known = || choices.iter().map(|c| c.0).collect::<Vec<_>>().join(", ");
        choices
            .iter()
            .find(|c| c.0 == v)
            .map(|c| c.1)
            .ok_or_else(|| Error::msg(format!("Option --{name} must be one of: {}.", known())))
    }
    /// The remaining words as one query.
    fn query(&self) -> Result<String> {
        if self.rest.iter().any(|w| w.as_bytes().starts_with(b"--")) {
            eprintln!("Warning: options after the first search term are treated as search terms.");
        }
        let text = self.rest.join(OsStr::new(" "));
        text.into_string()
            .map_err(|_| Error::msg("Error: the query is not valid UTF-8."))
    }
}

struct Context {
    config: Config,
    config_path: Option<PathBuf>,
    uuid: Option<String>,
    /// `--query=sexp`
    sexp: bool,
}

impl Context {
    fn index_dir(&self) -> Result<PathBuf> {
        Ok(self.config.paths()?.index_dir)
    }

    /// Opens the index and applies settings stored in it.
    fn open(&mut self) -> Result<Store> {
        let store = Store::open(&self.index_dir()?)?;
        self.config.use_database(store.config()?);
        self.check_uuid(&store)?;
        Ok(store)
    }

    fn check_uuid(&self, store: &Store) -> Result<()> {
        match &self.uuid {
            Some(want) if *want != store.revision()?.0 => Err(Error::msg(format!(
                "Error: requested database revision {want} does not match"
            ))),
            _ => Ok(()),
        }
    }

    fn parse(&self, text: &str) -> Result<Node> {
        let all = self.config.all();
        let scope = Scope {
            headers: all
                .keys()
                .filter_map(|k| Some(k.strip_prefix("index.header.")?.to_owned()))
                .collect(),
            saved: all
                .keys()
                .filter(|k| k.starts_with("query.") || k.starts_with("squery."))
                .filter_map(|k| Some((k.clone(), self.config.get(k)?)))
                .collect(),
            ..Scope::default()
        };
        let parsed = match self.sexp {
            true => sexp::parse(text, &scope)?,
            false => query::parse(text, &scope)?,
        };
        for w in &parsed.warnings {
            eprintln!("{w}");
        }
        if std::env::var_os("NOTMUCH_DEBUG_QUERY").is_some_and(|v| !v.is_empty()) {
            eprintln!(
                "Query string is:\n{text}\nParsed query is:\n{:?}",
                parsed.node
            );
        }
        Ok(parsed.node)
    }

    /// The mail root, if tags and file names are to be kept in step.
    fn sync_root(&self) -> Result<Option<PathBuf>> {
        Ok(match self.config.boolean("maildir.synchronize_flags")? {
            true => Some(self.config.paths()?.mail_root),
            false => None,
        })
    }
}

pub fn run(args: &[OsString]) -> Result<u8> {
    let global = Options::parse(args, &["config", "uuid"], &["help", "version"])?;
    if global.flag("version", false) {
        println!("notmuchmore {}", env!("CARGO_PKG_VERSION"));
        return Ok(0);
    }
    let Some((command, args)) = global.rest.split_first() else {
        println!("{USAGE}");
        return Ok(u8::from(!global.flag("help", false)));
    };
    if global.flag("help", false) || command == "help" {
        println!("{USAGE}");
        return Ok(0);
    }
    let command = command.to_string_lossy();
    let run: fn(&mut Context, &[OsString]) -> Result<u8> = match command.as_ref() {
        "new" => cmd_new,
        "search" => cmd_search,
        "show" => cmd_show,
        "address" => cmd_address,
        "reply" => cmd_reply,
        "count" => cmd_count,
        "tag" => cmd_tag,
        "dump" => cmd_dump,
        "restore" => cmd_restore,
        "config" => cmd_config,
        _ => {
            return Err(Error::msg(format!(
                "Error: Unknown command '{command}' (see \"notmuchmore help\")"
            )));
        }
    };
    let option = global.get("config");
    let mut ctx = Context {
        config: Config::load(option, Env::current())?,
        config_path: option.filter(|p| !p.is_empty()).map(PathBuf::from),
        uuid: global.text("uuid"),
        sexp: false,
    };
    run(&mut ctx, args)
}

/// Runs `f` on buffered standard output. A reader that goes away, such as
/// `head`, is a normal end.
fn output(f: impl FnOnce(&mut dyn Write) -> Result<()>) -> Result<()> {
    let mut out = stdout();
    let result = f(&mut out).and_then(|()| out.flush().map_err(write_error));
    match result {
        Err(Error::Io(_, e)) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        r => r,
    }
}

/// Hides control characters, with which a message could tell the terminal to
/// do things. Used only when writing to one.
struct Visible<W> {
    out: W,
    last: u8,
}

impl<W: Write> Write for Visible<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let mut shown = Vec::with_capacity(data.len());
        for &b in data {
            shown.push(match b {
                // `show` marks its sections with form feeds.
                b'\n' | b'\t' | 0x0c => b,
                0..0x20 | 0x7f => b'?',
                // U+0080 to U+009F, which become U+00BF.
                0x80..0xa0 if self.last == 0xc2 => 0xbf,
                _ => b,
            });
            self.last = b;
        }
        self.out.write_all(&shown)?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

fn stdout() -> BufWriter<Box<dyn Write>> {
    let out = io::stdout().lock();
    BufWriter::new(if out.is_terminal() {
        Box::new(Visible { out, last: 0 })
    } else {
        Box::new(out)
    })
}

fn write_error(e: io::Error) -> Error {
    e.into()
}

fn open_input(o: &Options) -> Result<Box<dyn Read>> {
    match o.get("input").filter(|p| *p != "-") {
        None => Ok(Box::new(io::stdin())),
        Some(p) => {
            let file = std::fs::File::open(p).map_err(|e| Error::Io(p.into(), e))?;
            Ok(Box::new(file))
        }
    }
}

/// Which query language `--query` asks for (CLI-9).
fn is_sexp(o: &Options) -> Result<bool> {
    o.choice("query", &[("infix", false), ("sexp", true)], false)
}

const STYLES: &[(&str, Style)] = &[
    ("text", Style::Text),
    ("text0", Style::Text0),
    ("json", Style::Structured(Format::Json)),
    ("sexp", Style::Structured(Format::Sexp)),
];

const EXCLUDE: &[(&str, Exclude)] = &[
    ("true", Exclude::True),
    ("false", Exclude::False),
    ("all", Exclude::All),
    ("flag", Exclude::Flag),
];

fn cmd_new(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let o = Options::parse(
        args,
        &["decrypt"],
        &[
            "quiet",
            "verbose",
            "hooks",
            "no-hooks",
            "full-scan",
            "allow-empty",
        ],
    )?;
    if !o.rest.is_empty() {
        return Err(Error::msg("Error: 'new' takes no arguments."));
    }
    let interrupt = Arc::default();
    for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        signal_hook::flag::register(signal, Arc::clone(&interrupt))
            .map_err(|e| Error::Io("signal".into(), e))?;
    }
    if Store::exists(&ctx.index_dir()?) {
        ctx.open()?;
    }
    let options = NewOptions {
        quiet: o.flag("quiet", false),
        verbose: o.flag("verbose", false),
        no_hooks: o.flag("no-hooks", false) || !o.flag("hooks", true),
        full_scan: o.flag("full-scan", false),
        allow_empty: o.flag("allow-empty", false),
        interrupt,
    };
    let start = Instant::now();
    let report = new::run(&mut ctx.config, ctx.config_path.as_deref(), &options)?;
    if !options.quiet {
        print_report(&report, start.elapsed());
    }
    if report.interrupted {
        eprintln!("Interrupted. Run 'new' again to continue.");
    } else if report.errors > 0 {
        eprintln!(
            "Note: {} files or directories could not be read.",
            report.errors
        );
    }
    Ok(u8::from(report.interrupted || report.errors > 0))
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn print_report(r: &Report, took: Duration) {
    if r.processed > 0 {
        let secs = took.as_secs();
        let time = match secs {
            0 => "almost no time".to_owned(),
            1..60 => format!("{secs}s"),
            60..3600 => format!("{}m {}s", secs / 60, secs % 60),
            _ => format!("{}h {}m {}s", secs / 3600, secs / 60 % 60, secs % 60),
        };
        let rate = (r.processed as u64)
            .checked_div(secs)
            .map_or(String::new(), |n| format!(" ({n} files/sec.)"));
        println!(
            "Processed {} in {time}{rate}{}",
            plural(r.processed, "file", "total files"),
            if rate.is_empty() { "." } else { "" }
        );
    }
    let mut parts = vec![match r.added {
        0 => "No new mail.".to_owned(),
        n => format!(
            "Added {} to the database.",
            plural(n, "new message", "new messages")
        ),
    }];
    if r.removed > 0 {
        parts.push(format!(
            "Removed {}.",
            plural(r.removed, "message", "messages")
        ));
    }
    if r.renamed > 0 {
        parts.push(format!(
            "Detected {}.",
            plural(r.renamed, "file rename", "file renames")
        ));
    }
    println!("{}", parts.join(" "));
}

#[derive(Clone, Copy, PartialEq)]
enum Style {
    Text,
    Text0,
    Structured(Format),
}

/// Writes simple lists in any style.
struct Items<'a> {
    style: Style,
    list: Option<ListWriter<'a>>,
    out: Option<&'a mut dyn Write>,
}

impl<'a> Items<'a> {
    fn new(style: Style, out: &'a mut dyn Write) -> Self {
        match style {
            Style::Structured(f) => Items {
                style,
                list: Some(ListWriter::new(out, f)),
                out: None,
            },
            _ => Items {
                style,
                list: None,
                out: Some(out),
            },
        }
    }
    fn item(&mut self, prefix: &str, value: &[u8]) -> Result<()> {
        let end: &[u8] = if self.style == Style::Text0 {
            b"\0"
        } else {
            b"\n"
        };
        match (&mut self.list, &mut self.out) {
            (Some(l), _) => l.item(&String::from_utf8_lossy(value).as_ref().into()),
            (_, Some(out)) => out.write_all(&[prefix.as_bytes(), value, end].concat()),
            _ => Ok(()),
        }
        .map_err(write_error)
    }
    /// A message ID. As text it is a query that finds just this message, and
    /// raw, as in notmuch, wherever that is possible (SRC-14).
    fn id(&mut self, mid: &str) -> Result<()> {
        match self.style {
            Style::Structured(_) => self.item("", mid.as_bytes()),
            _ => self.item("", query::lone_id_term(mid).as_bytes()),
        }
    }
    fn finish(self) -> Result<()> {
        self.list
            .map_or(Ok(()), ListWriter::finish)
            .map_err(write_error)
    }
}

fn cmd_search(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let takes = [
        "format",
        "format-version",
        "output",
        "sort",
        "offset",
        "limit",
        "exclude",
        "duplicate",
        "query",
    ];
    let o = Options::parse(args, &takes, &[])?;
    ctx.sexp = is_sexp(&o)?;
    need_terms(&o, "search")?;
    let style = o.choice("format", STYLES, Style::Text)?;
    let version = match format_version(&o)? {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    let outputs = ["summary", "threads", "messages", "files", "tags"].map(|n| (n, n));
    let what = o.choice("output", &outputs, "summary")?;
    let oldest = o.choice(
        "sort",
        &[("newest-first", false), ("oldest-first", true)],
        false,
    )?;
    let exclude = o.choice("exclude", EXCLUDE, Exclude::True)?;
    let limit = o.number("limit")?;
    let window = Window {
        offset: o.number("offset")?.unwrap_or(0),
        limit: limit.and_then(|n| u64::try_from(n).ok()),
    };
    let duplicate = match o.number("duplicate")? {
        Some(n) if n < 1 => return Err(Error::msg("Error: --duplicate must be at least 1.")),
        n => n.map(|n| n as usize),
    };
    if style == Style::Text0 && what == "summary" {
        return Err(Error::msg(
            "Error: --format=text0 is not compatible with --output=summary.",
        ));
    }
    let store = ctx.open()?;
    let node = ctx.parse(&o.query()?)?;
    let root = ctx.config.paths()?.mail_root;
    let separators = (
        ctx.config
            .get("search.authors_separator")
            .unwrap_or_default(),
        ctx.config
            .get("search.authors_matched_separator")
            .unwrap_or_default(),
    );
    output(|out| {
        store.read(|c| {
            let mut search =
                Search::new(c, &node, exclude, &ctx.config.list("search.exclude_tags"))?;
            search.oldest_first = oldest;
            if what == "summary" {
                let separators = (separators.0.as_str(), separators.1.as_str());
                if let Style::Structured(f) = style {
                    let mut list = ListWriter::new(out, f);
                    search.summaries(window, separators, |s| {
                        list.item(&s.value(version > 1)).map_err(write_error)
                    })?;
                    return list.finish().map_err(write_error);
                }
                return search.summaries(window, separators, |s| {
                    writeln!(out, "{}", s.text()).map_err(write_error)
                });
            }
            let mut items = Items::new(style, out);
            match what {
                "threads" => {
                    search.threads(window, |t| items.item("thread:", thread_name(t).as_bytes()))?
                }
                "messages" => search.messages(window, |id, mid| {
                    let enough = match duplicate {
                        Some(n) => notmuchmore::store::files_of(c, id)?.len() >= n,
                        None => true,
                    };
                    if enough { items.id(&mid) } else { Ok(()) }
                })?,
                "files" => search.files(window, duplicate, |f: FilePath| {
                    items.item("", f.under(&root).as_os_str().as_bytes())
                })?,
                _ => search.tags()?.iter().try_for_each(|t| items.item("", t))?,
            }
            items.finish()
        })
    })?;
    Ok(0)
}

/// The structured output format to write, or else the exit code.
fn format_version(o: &Options) -> Result<std::result::Result<i64, u8>> {
    Ok(match o.number("format-version")?.unwrap_or(5) {
        v if v < 1 => {
            eprintln!("Error: format version {v} is no longer supported. The oldest is 1.");
            Err(20)
        }
        v if v > 5 => {
            eprintln!("Error: format version {v} is newer than this program knows (5).");
            Err(21)
        }
        v => Ok(v),
    })
}

/// Encrypted mail is outside what this program does. Say so rather than
/// showing the message as if it had been checked.
fn warn_about_crypto(o: &Options) -> Result<()> {
    let modes = [
        ("false", false),
        ("auto", false),
        ("true", true),
        ("stash", true),
    ];
    if o.choice("decrypt", &modes, false)? || o.flag("verify", false) {
        eprintln!(
            "Warning: notmuchmore cannot decrypt mail or check signatures. It is shown as it is."
        );
    }
    Ok(())
}

fn cmd_show(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let takes = [
        "format",
        "format-version",
        "part",
        "duplicate",
        "sort",
        "offset",
        "limit",
        "decrypt",
        "query",
    ];
    let flags = ["entire-thread", "exclude", "body", "include-html", "verify"];
    let o = Options::parse(args, &takes, &flags)?;
    ctx.sexp = is_sexp(&o)?;
    need_terms(&o, "show")?;
    let version = match format_version(&o)? {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    warn_about_crypto(&o)?;
    // Negative numbers stand for none, as in notmuch.
    let number = |name| Ok::<_, Error>(o.number(name)?.and_then(|n| usize::try_from(n).ok()));
    let part = number("part")?;
    let duplicate = number("duplicate")?.filter(|n| *n > 0);
    let styles = [
        ("text", show::Style::Text),
        ("json", show::Style::Structured(Format::Json)),
        ("sexp", show::Style::Structured(Format::Sexp)),
        ("mbox", show::Style::Mbox),
        ("raw", show::Style::Raw),
    ];
    let usual = match part {
        Some(_) => show::Style::Raw,
        None => show::Style::Text,
    };
    let style = o.choice("format", &styles, usual)?;
    if part.is_some_and(|p| p > 0) && style == show::Style::Mbox {
        return Err(Error::msg(
            "Error: specifying parts is incompatible with mbox output format.",
        ));
    }
    let limit = o.number("limit")?;
    let sorts = [("newest-first", false), ("oldest-first", true)];
    let oldest = o.choice("sort", &sorts, false)?;
    let html = o.flag("include-html", false);
    let options = show::Options {
        style,
        version,
        entire_thread: o.flag("entire-thread", matches!(style, show::Style::Structured(_))),
        part,
        duplicate,
        body: o.flag("body", true).then_some(Body { html }),
        extra_headers: ctx.config.list("show.extra_headers"),
        window: Window {
            offset: o.number("offset")?.unwrap_or(0),
            limit: limit.and_then(|n| u64::try_from(n).ok()),
        },
    };
    let single = part.is_some() || duplicate.is_some() || style == show::Style::Raw;
    // One message that was asked for by name is shown even if it is excluded.
    let exclude = match (single, o.flag("exclude", true)) {
        (true, _) => Exclude::False,
        (_, true) => Exclude::True,
        (_, false) => Exclude::Flag,
    };
    let store = ctx.open()?;
    let node = ctx.parse(&o.query()?)?;
    let root = ctx.config.paths()?.mail_root;
    let mut good = true;
    output(|out| {
        store.read(|c| {
            let mut search =
                Search::new(c, &node, exclude, &ctx.config.list("search.exclude_tags"))?;
            search.oldest_first = oldest;
            let shower = Shower {
                c,
                root: &root,
                options: &options,
            };
            if single {
                shower.show_single(&search, out)
            } else {
                good = shower.show_threads(&search, out)?;
                Ok(())
            }
        })
    })?;
    Ok(u8::from(!good))
}

fn need_terms(o: &Options, command: &str) -> Result<()> {
    if o.rest.iter().all(|w| w.as_bytes().trim_ascii().is_empty()) {
        return Err(Error::msg(format!(
            "Error: notmuchmore {command} requires at least one search term."
        )));
    }
    Ok(())
}

fn cmd_address(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let takes = [
        "format",
        "format-version",
        "output",
        "sort",
        "exclude",
        "deduplicate",
        "query",
    ];
    let o = Options::parse(args, &takes, &[])?;
    ctx.sexp = is_sexp(&o)?;
    need_terms(&o, "address")?;
    let style = o.choice("format", STYLES, Style::Text)?;
    if let Err(code) = format_version(&o)? {
        return Ok(code);
    }
    let outputs = o.all("output");
    if let Some(bad) = outputs
        .iter()
        .find(|w| !["sender", "recipients", "count", "address"].contains(&w.as_str()))
    {
        return Err(Error::msg(format!(
            "Option --output must be one of: sender, recipients, count, address. Not '{bad}'."
        )));
    }
    let has = |w: &str| outputs.iter().any(|o| o == w);
    let dedup = [
        ("no", Dedup::No),
        ("mailbox", Dedup::Mailbox),
        ("address", Dedup::Address),
    ];
    let options = address::Options {
        sender: has("sender") || !has("recipients"),
        recipients: has("recipients"),
        count: has("count"),
        address_only: has("address"),
        dedup: o.choice("deduplicate", &dedup, Dedup::Mailbox)?,
    };
    if options.count && options.dedup == Dedup::No {
        return Err(Error::msg(
            "Error: --output=count is not applicable with --deduplicate=no.",
        ));
    }
    let sorts = [("newest-first", false), ("oldest-first", true)];
    let oldest = o.choice("sort", &sorts, false)?;
    let exclude = o.choice("exclude", EXCLUDE, Exclude::True)?;
    let store = ctx.open()?;
    let node = ctx.parse(&o.query()?)?;
    let root = ctx.config.paths()?.mail_root;
    output(|out| {
        store.read(|c| {
            let mut search =
                Search::new(c, &node, exclude, &ctx.config.list("search.exclude_tags"))?;
            search.oldest_first = oldest;
            if let Style::Structured(f) = style {
                let mut list = ListWriter::new(out, f);
                address::addresses(c, &root, &search, &options, |a| {
                    Ok(list.item(&a.value(&options))?)
                })?;
                return Ok(list.finish()?);
            }
            let mut items = Items::new(style, out);
            address::addresses(c, &root, &search, &options, |a| {
                items.item("", a.text(&options).as_bytes())
            })
        })
    })?;
    Ok(0)
}

fn cmd_reply(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let takes = [
        "format",
        "format-version",
        "reply-to",
        "decrypt",
        "duplicate",
        "query",
    ];
    let o = Options::parse(args, &takes, &[])?;
    ctx.sexp = is_sexp(&o)?;
    need_terms(&o, "reply")?;
    let styles = [
        ("default", reply::Style::Default),
        ("headers-only", reply::Style::HeadersOnly),
        ("json", reply::Style::Structured(Format::Json)),
        ("sexp", reply::Style::Structured(Format::Sexp)),
    ];
    let style = o.choice("format", &styles, reply::Style::Default)?;
    let version = match format_version(&o)? {
        Ok(v) => v,
        Err(code) => return Ok(code),
    };
    warn_about_crypto(&o)?;
    let all = o.choice("reply-to", &[("all", true), ("sender", false)], true)?;
    let duplicate = o.number("duplicate")?;
    let options = show::Options {
        style: show::Style::Text,
        version,
        entire_thread: false,
        part: None,
        duplicate: duplicate
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0),
        body: Some(Body { html: false }),
        extra_headers: ctx.config.list("show.extra_headers"),
        window: Window::default(),
    };
    let mut addresses = ctx.config.list("user.primary_email");
    addresses.extend(ctx.config.list("user.other_email"));
    let user = reply::User {
        name: ctx.config.get("user.name").unwrap_or_default(),
        addresses,
    };
    let store = ctx.open()?;
    let node = ctx.parse(&o.query()?)?;
    let root = ctx.config.paths()?.mail_root;
    output(|out| {
        store.read(|c| {
            let search = Search::new(c, &node, Exclude::False, &[])?;
            let shower = Shower {
                c,
                root: &root,
                options: &options,
            };
            reply::reply(&shower, &search, &user, style, all, out)
        })
    })?;
    Ok(0)
}

fn cmd_count(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let o = Options::parse(
        args,
        &["output", "exclude", "input", "query"],
        &["batch", "lastmod"],
    )?;
    ctx.sexp = is_sexp(&o)?;
    let what = o.choice(
        "output",
        &["messages", "threads", "files"].map(|n| (n, n)),
        "messages",
    )?;
    let exclude = o.choice("exclude", &EXCLUDE[..2], Exclude::True)?;
    let batch = o.flag("batch", false) || o.get("input").is_some();
    if batch && !o.rest.is_empty() {
        return Err(Error::msg(
            "Error: --batch and command-line query cannot be combined.",
        ));
    }
    let store = ctx.open()?;
    let excluded = ctx.config.list("search.exclude_tags");
    let lastmod = o.flag("lastmod", false);
    let line = |text: &str| -> Result<String> {
        let node = ctx.parse(text)?;
        store.read(|c| {
            let s = Search::new(c, &node, exclude, &excluded)?;
            let n = match what {
                "threads" => s.count_threads()?,
                "files" => s.count_files()?,
                _ => s.count_messages(),
            };
            if !lastmod {
                return Ok(n.to_string());
            }
            // From the same snapshot, or a client could miss a change.
            let (uuid, revision) = store::revision(c)?;
            Ok(format!("{n}\t{uuid}\t{revision}"))
        })
    };
    output(|out| {
        if !batch {
            return writeln!(out, "{}", line(&o.query()?)?).map_err(write_error);
        }
        for text in io::BufReader::new(open_input(&o)?).lines() {
            let text = text.map_err(|e| Error::Io("input".into(), e))?;
            writeln!(out, "{}", line(&text)?).map_err(write_error)?;
        }
        Ok(())
    })?;
    Ok(0)
}

/// Finds the messages a tag change applies to. Excluded ones count (TAG-6).
fn changes(
    ctx: &Context,
    store: &Store,
    text: &str,
    ops: &[TagOp],
    clear: bool,
) -> Result<Vec<Change>> {
    let node = ctx.parse(text)?;
    let ids = store.read(|c| node.matches(c))?;
    Ok(ids
        .iter()
        .map(|msg| Change {
            msg,
            clear,
            ops: ops.to_vec(),
        })
        .collect())
}

fn cmd_tag(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    // Options stop at the first tag, which can start with `-`.
    let n = args
        .iter()
        .position(|a| !a.as_bytes().starts_with(b"--") || a == "--")
        .unwrap_or(args.len());
    let input_value = |i: usize| args[i] == "--input" && i + 1 == n;
    let n = if n > 0 && n < args.len() && input_value(n - 1) {
        n + 1
    } else {
        n
    };
    let o = Options::parse(&args[..n], &["input", "query"], &["batch", "remove-all"])?;
    ctx.sexp = is_sexp(&o)?;
    let clear = o.flag("remove-all", false);
    let mut words = args[n..].iter().peekable();
    let mut ops = Vec::new();
    while let Some(word) = words.next_if(|w| matches!(w.as_bytes().first(), Some(b'+' | b'-'))) {
        if word == "--" {
            break;
        }
        ops.extend(TagOp::parse(word.as_bytes())?);
    }
    let query = Options {
        values: Vec::new(),
        rest: words.cloned().collect(),
    };

    if o.flag("batch", false) || o.get("input").is_some() {
        if !ops.is_empty() || !query.rest.is_empty() {
            return Err(Error::msg(
                "Error: --batch cannot be combined with tags or a query.",
            ));
        }
        return tag_batch(ctx, &o, clear);
    }
    if ops.is_empty() && !clear {
        return Err(Error::msg(
            "Error: 'notmuchmore tag' requires at least one tag to add or remove.",
        ));
    }
    if query
        .rest
        .iter()
        .all(|w| w.as_bytes().trim_ascii().is_empty())
    {
        return Err(Error::msg(
            "Error: notmuchmore tag requires at least one search term.",
        ));
    }
    let mut store = ctx.open()?;
    let todo = changes(ctx, &store, &query.query()?, &ops, clear)?;
    tagop::change(&mut store, &todo, ctx.sync_root()?.as_deref())?;
    Ok(0)
}

fn tag_batch(ctx: &mut Context, o: &Options, clear: bool) -> Result<u8> {
    let mut store = ctx.open()?;
    let root = ctx.sync_root()?;
    let input = o.get("input").filter(|p| *p != "-").map(PathBuf::from);
    let mut input: Box<dyn Read + Send> = match input {
        None => Box::new(io::stdin()),
        Some(p) => Box::new(std::fs::File::open(&p).map_err(|e| Error::Io(p, e))?),
    };
    // Read elsewhere, so that a slow writer of tags does not hold up others.
    let (send, lines) = crossbeam_channel::bounded(1024);
    std::thread::spawn(move || {
        for line in io::BufReader::new(&mut input).split(b'\n') {
            if send.send(line).is_err() {
                return;
            }
        }
    });
    let good = tagop::batch(&mut store, &lines, clear, root.as_deref(), |q| ctx.parse(q))?;
    Ok(u8::from(!good))
}

const DUMP_FORMATS: [(&str, Option<dump::Format>); 3] = [
    ("batch-tag", Some(dump::Format::BatchTag)),
    ("sup", Some(dump::Format::Sup)),
    ("auto", None),
];

fn cmd_dump(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let o = Options::parse(args, &["format", "include", "output", "query"], &["gzip"])?;
    ctx.sexp = is_sexp(&o)?;
    let format = o
        .choice("format", &DUMP_FORMATS[..2], DUMP_FORMATS[0].1)?
        .unwrap_or(dump::Format::BatchTag);
    let include = Include::parse(&o.all("include"))?;
    let store = ctx.open()?;
    let node = ctx.parse(&o.query()?)?;
    let gzip = o.flag("gzip", false);
    let write = |out: &mut dyn Write| -> Result<()> {
        if !gzip {
            return dump::dump(&store, node, format, include, out);
        }
        let mut z = flate2::write::GzEncoder::new(out, flate2::Compression::default());
        dump::dump(&store, node, format, include, &mut z)?;
        z.finish().map(|_| ()).map_err(write_error)
    };
    match o.get("output") {
        None => {
            // Unlike a search, a dump cut short is a failed backup.
            let mut out = stdout();
            write(&mut out)?;
            out.flush().map_err(write_error)?;
        }
        Some(path) => {
            let mut data = Vec::new();
            write(&mut data)?;
            write_atomically(Path::new(path), &data)?;
        }
    }
    Ok(0)
}

fn cmd_restore(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let o = Options::parse(args, &["format", "include", "input"], &["accumulate"])?;
    if !o.rest.is_empty() {
        return Err(Error::msg(
            "Error: 'restore' takes no arguments. Use --input=FILE.",
        ));
    }
    let format = o.choice("format", &DUMP_FORMATS, None)?;
    let include = Include::parse(&o.all("include"))?;
    let mut store = ctx.open()?;
    let sync = ctx.sync_root()?;
    let options = RestoreOptions {
        accumulate: o.flag("accumulate", false),
        format,
        include,
        sync: sync.as_deref(),
    };
    dump::restore(&mut store, open_input(&o)?, &options)?;
    Ok(0)
}

fn cmd_config(ctx: &mut Context, args: &[OsString]) -> Result<u8> {
    let words = |a: &[OsString]| -> Result<Vec<String>> {
        a.iter()
            .map(|w| {
                w.clone()
                    .into_string()
                    .map_err(|_| Error::msg("Error: settings must be valid UTF-8."))
            })
            .collect()
    };
    let words = words(args)?;
    if Store::exists(&ctx.index_dir()?) {
        ctx.open()?;
    }
    match words
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["list"] => output(|out| {
            ctx.config
                .all()
                .iter()
                .try_for_each(|(k, v)| writeln!(out, "{k}={v}"))
                .map_err(write_error)
        })?,
        ["get", key] => output(|out| {
            ctx.config
                .show(key)
                .iter()
                .try_for_each(|v| writeln!(out, "{v}"))
                .map_err(write_error)
        })?,
        ["set", "--database", key, ..] => {
            Config::check_database_key(key)?;
            let value = Config::encode(&words[3..]).unwrap_or_default();
            ctx.open()?.write(|tx| tx.set_config(key, &value))?;
        }
        ["set", key, ..] => ctx.config.set(key, &words[2..])?,
        _ => {
            return Err(Error::msg(
                "Usage: notmuchmore config list | get KEY | set [--database] KEY [VALUE...]",
            ));
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        Options::parse(&args, &["limit"], &["batch"])
    }

    #[test]
    fn option_forms() {
        for args in [
            &["--limit=3", "q"][..],
            &["--limit:3", "q"],
            &["--limit", "3", "q"],
            &["--limit=3", "--", "q"],
        ] {
            let o = parse(args).unwrap();
            assert_eq!(
                (o.number("limit").unwrap(), o.query().unwrap()),
                (Some(3), "q".into()),
                "{args:?}"
            );
        }
        assert!(parse(&["--batch"]).unwrap().flag("batch", false));
        assert!(!parse(&["--no-batch"]).unwrap().flag("batch", true));
        assert!(!parse(&["--batch=false"]).unwrap().flag("batch", true));
        assert_eq!(
            parse(&["q", "--limit=1"]).unwrap().query().unwrap(),
            "q --limit=1"
        );
        for bad in [&["--bogus"][..], &["--limit"], &["--batch=maybe"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn terminals_get_no_control_characters() {
        let mut v = Visible {
            out: Vec::new(),
            last: 0,
        };
        // Also when split in the middle of a character.
        for part in [
            &b"a\x1b]0;x\x07\n\tcaf\xc3\xa9\xc2"[..],
            b"\x9b1m \xe2\x80\x93",
        ] {
            v.write_all(part).unwrap();
        }
        assert_eq!(v.out, "a?]0;x?\n\tcafé\u{bf}1m –".as_bytes());
    }
}

//! Configuration (§3): the key file, where it is, and what overrides what.

use crate::error::{Error, Result};
use crate::message::IndexConfig;
use crate::store::Tag;
use regex::Regex;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};

/// The environment, passed in so that tests need not change the real one.
#[derive(Debug, Clone, Default)]
pub struct Env(pub HashMap<OsString, OsString>);

impl Env {
    pub fn current() -> Self {
        let mut vars: HashMap<OsString, OsString> = std::env::vars_os().collect();
        if let Some(name) = full_name().filter(|_| !vars.contains_key(OsStr::new("NAME"))) {
            vars.insert("NAME".into(), name.into());
        }
        Env(vars)
    }
    fn get(&self, name: &str) -> Option<&OsStr> {
        self.0
            .get(OsStr::new(name))
            .map(OsString::as_os_str)
            .filter(|v| !v.is_empty())
    }
    fn path(&self, name: &str) -> Option<PathBuf> {
        self.get(name).map(PathBuf::from)
    }
    fn home(&self) -> Result<PathBuf> {
        self.path("HOME")
            .ok_or_else(|| Error::msg("Error: $HOME is not set."))
    }
}

/// The user's name in the list of accounts.
fn full_name() -> Option<String> {
    let uid = rustix::process::getuid().as_raw().to_string();
    let accounts = std::fs::read("/etc/passwd").ok()?;
    let accounts = String::from_utf8_lossy(&accounts);
    let mut lines = accounts.lines().map(|l| l.split(':').collect::<Vec<_>>());
    let account = lines.find(|f| f.get(2) == Some(&uid.as_str()))?;
    // Office and telephone may follow.
    let name = account.get(4)?.split(',').next()?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// A key file, kept as lines so that edits preserve everything else (CFG-2).
#[derive(Debug, Clone, Default)]
struct KeyFile {
    lines: Vec<String>,
}

enum Line<'a> {
    Section(&'a str),
    Entry(&'a str, &'a str),
    Other,
}

fn classify(line: &str) -> Option<Line<'_>> {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return Some(Line::Other);
    }
    if let Some(s) = t.strip_prefix('[') {
        return s.strip_suffix(']').map(Line::Section);
    }
    let (k, v) = line.split_once('=')?;
    let k = k.trim();
    (!k.is_empty()).then(|| Line::Entry(k, v.trim_start()))
}

impl KeyFile {
    fn parse(text: &str, path: &Path) -> Result<Self> {
        let mut in_section = false;
        for (i, line) in text.lines().enumerate() {
            let bad = match classify(line) {
                None => true,
                Some(Line::Section(_)) => {
                    in_section = true;
                    false
                }
                Some(Line::Entry(..)) => !in_section,
                Some(Line::Other) => false,
            };
            if bad {
                return Err(Error::msg(format!(
                    "Error: cannot parse {} line {}: {line}",
                    path.display(),
                    i + 1
                )));
            }
        }
        Ok(KeyFile {
            lines: text.lines().map(str::to_owned).collect(),
        })
    }

    /// Every entry as (`section.key`, raw value, line index).
    fn entries(&self) -> impl Iterator<Item = (String, &str, usize)> {
        let mut section = "";
        self.lines
            .iter()
            .enumerate()
            .filter_map(move |(i, line)| match classify(line)? {
                Line::Section(s) => {
                    section = s;
                    None
                }
                Line::Entry(k, v) => Some((format!("{section}.{k}"), v, i)),
                Line::Other => None,
            })
    }

    /// Sets or, with `None`, removes a key.
    fn set(&mut self, key: &str, value: Option<&str>) -> Result<()> {
        let (section, name) = split_key(key)?;
        let found: Vec<usize> = self
            .entries()
            .filter(|(k, ..)| k == key)
            .map(|(.., i)| i)
            .collect();
        if let (Some(v), Some(&last)) = (value, found.last()) {
            self.lines[last] = format!("{name}={v}");
            return Ok(());
        }
        for i in found.into_iter().rev() {
            self.lines.remove(i);
        }
        let Some(v) = value else { return Ok(()) };
        let entry = format!("{name}={v}");
        let is = |line: &String, want: Option<&str>| match classify(line) {
            Some(Line::Section(s)) => want.is_none_or(|w| w == s),
            _ => false,
        };
        match self.lines.iter().position(|l| is(l, Some(section))) {
            Some(start) => {
                let mut at = self.lines[start + 1..]
                    .iter()
                    .position(|l| is(l, None))
                    .map_or(self.lines.len(), |n| start + 1 + n);
                while at > start + 1 && self.lines[at - 1].trim().is_empty() {
                    at -= 1;
                }
                self.lines.insert(at, entry);
            }
            None => {
                if self.lines.last().is_some_and(|l| !l.trim().is_empty()) {
                    self.lines.push(String::new());
                }
                self.lines.extend([format!("[{section}]"), entry]);
            }
        }
        Ok(())
    }
}

fn split_key(key: &str) -> Result<(&str, &str)> {
    let bad = |s: &str| s.is_empty() || s.trim() != s || s.contains(['\n', '\r', '=', '[', ']']);
    match key.split_once('.') {
        Some((s, k)) if !bad(s) && !bad(k) && !k.starts_with('#') => Ok((s, k)),
        _ => Err(Error::msg(format!("Invalid configuration key: {key}"))),
    }
}

fn escape(value: &str, list_item: bool) -> String {
    let mut out = String::new();
    for (i, c) in value.chars().enumerate() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            ' ' if i == 0 => out.push_str("\\s"),
            ';' if list_item => out.push_str("\\;"),
            c => out.push(c),
        }
    }
    out
}

fn unescape(value: &str) -> String {
    let mut out = String::new();
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some('s') => out.push(' '),
            Some('\\') | None => out.push('\\'),
            // Not an escape: regexes in new.ignore rely on this.
            Some(c) => out.extend(['\\', c]),
        }
    }
    out
}

/// Splits a raw list value. White space around items does not count (CFG-4).
fn split_list(raw: &str) -> Vec<String> {
    let mut items = vec![String::new()];
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        let item = items.last_mut().expect("never empty");
        match c {
            '\\' if chars.peek() == Some(&';') => item.push(chars.next().expect("peeked")),
            '\\' => {
                item.push(c);
                item.extend(chars.next());
            }
            ';' => items.push(String::new()),
            c => item.push(c),
        }
    }
    items
        .iter()
        .map(|i| unescape(i.trim()))
        .filter(|i| !i.is_empty())
        .collect()
}

/// Where things are.
#[derive(Debug, Clone, PartialEq)]
pub struct Paths {
    pub mail_root: PathBuf,
    /// `database.path` as configured.
    pub database: PathBuf,
    /// Directory holding the index itself.
    pub index_dir: PathBuf,
    pub hook_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct Config {
    file: Option<KeyFile>,
    path: Option<PathBuf>,
    /// Settings stored in the database, below the file in precedence.
    database: BTreeMap<String, String>,
    env: Env,
}

const FEATURES: [&str; 4] = ["compact", "field_processor", "retry_lock", "sexp_queries"];

impl Config {
    /// Loads the file found by §3.2. An empty `option` means "no file".
    pub fn load(option: Option<&OsStr>, env: Env) -> Result<Self> {
        let path = match option {
            Some(p) if p.is_empty() => None,
            Some(p) => Some(PathBuf::from(p)),
            None => Some(find_file(&env)?),
        };
        let file = match &path {
            None => None,
            Some(p) => {
                let missing = |e| {
                    Error::msg(format!(
                        "Error: cannot load config file {}: {e}",
                        p.display()
                    ))
                };
                let text = std::fs::read_to_string(p).map_err(missing)?;
                Some(KeyFile::parse(&text, p)?)
            }
        };
        Ok(Config {
            file,
            path,
            database: BTreeMap::new(),
            env,
        })
    }

    /// Like [`Config::load`], but starts a new file if there is none.
    pub fn load_or_new(option: Option<&OsStr>, env: Env) -> Result<Self> {
        let path = match option {
            Some(p) => PathBuf::from(p),
            None => find_file(&env).or_else(|_| Ok::<_, Error>(env.home()?.join(dotfile(&env))))?,
        };
        if path.exists() {
            return Self::load(Some(path.as_os_str()), env);
        }
        Ok(Config {
            file: Some(KeyFile::parse(TEMPLATE, &path)?),
            path: Some(path),
            database: BTreeMap::new(),
            env,
        })
    }

    /// Whether there is a config file to load.
    pub fn is_configured(env: &Env) -> bool {
        find_file(env).is_ok_and(|p| p.exists())
    }

    fn file_value(&self, key: &str) -> Option<&str> {
        self.file
            .as_ref()?
            .entries()
            .filter(|(k, ..)| k == key)
            .last()
            .map(|(_, v, _)| v)
    }

    /// The value as written, before unescaping.
    fn raw(&self, key: &str) -> Option<String> {
        self.file_value(key)
            .map(str::to_owned)
            .or_else(|| self.database.get(key).cloned())
            .or_else(|| self.default(key))
    }

    fn default(&self, key: &str) -> Option<String> {
        if let Some(f) = key.strip_prefix("built_with.") {
            return Some(FEATURES.contains(&f).to_string());
        }
        let paths = || self.paths().ok();
        let show = |p: PathBuf| escape(&p.to_string_lossy(), false);
        Some(match key {
            "database.path" => show(paths()?.database),
            "database.mail_root" => show(paths()?.mail_root),
            "database.hook_dir" => show(paths()?.hook_dir),
            "database.backup_dir" => show(paths()?.index_dir.join("backups")),
            "database.autocommit" => "8000".into(),
            "user.name" => self.env.get("NAME")?.to_string_lossy().into_owned(),
            "user.primary_email" => match self.env.get("EMAIL") {
                Some(e) => e.to_string_lossy().into_owned(),
                None => format!("{}@localhost", self.env.get("USER")?.to_string_lossy()),
            },
            "new.tags" => "unread;inbox;".into(),
            "new.ignore" | "search.exclude_tags" | "index.as_text" => String::new(),
            "search.authors_separator" => ", ".into(),
            "search.authors_matched_separator" => "| ".into(),
            "maildir.synchronize_flags" => "true".into(),
            "index.decrypt" => "auto".into(),
            _ => return None,
        })
    }

    pub fn get(&self, key: &str) -> Option<String> {
        self.raw(key).map(|v| unescape(&v))
    }

    pub fn list(&self, key: &str) -> Vec<String> {
        self.raw(key).map(|v| split_list(&v)).unwrap_or_default()
    }

    pub fn boolean(&self, key: &str) -> Result<bool> {
        match self.get(key).as_deref().map(str::trim) {
            Some("true" | "yes" | "1") => Ok(true),
            Some("false" | "no" | "0" | "") | None => Ok(false),
            Some(v) => Err(Error::msg(format!(
                "Error: {key} must be true or false, not '{v}'."
            ))),
        }
    }

    /// The tags that new messages get.
    pub fn new_tags(&self) -> BTreeSet<Tag> {
        let tags = self.list("new.tags").into_iter();
        tags.map(String::into_bytes).collect()
    }

    pub fn autocommit(&self) -> Result<u64> {
        let v = self.get("database.autocommit").unwrap_or_default();
        v.trim().parse().map_err(|_| {
            Error::msg(format!(
                "Error: database.autocommit must be a number, not '{v}'."
            ))
        })
    }

    /// What `config get` prints: one line per list item.
    pub fn show(&self, key: &str) -> Vec<String> {
        let is_list = matches!(
            key,
            "new.tags"
                | "new.ignore"
                | "search.exclude_tags"
                | "user.other_email"
                | "index.as_text"
        );
        match self.raw(key) {
            Some(v) if is_list || (v.contains(';') && !key.contains("query.")) => split_list(&v),
            Some(v) => vec![unescape(&v)],
            None => Vec::new(),
        }
    }

    /// Every setting as (key, raw value), sorted.
    pub fn all(&self) -> BTreeMap<String, String> {
        let mut out = BTreeMap::new();
        const KEYS: [&str; 15] = [
            "database.autocommit",
            "database.backup_dir",
            "database.hook_dir",
            "database.mail_root",
            "database.path",
            "index.as_text",
            "index.decrypt",
            "maildir.synchronize_flags",
            "new.ignore",
            "new.tags",
            "search.authors_matched_separator",
            "search.authors_separator",
            "search.exclude_tags",
            "user.name",
            "user.primary_email",
        ];
        for key in KEYS
            .iter()
            .map(|k| k.to_string())
            .chain(FEATURES.iter().map(|f| format!("built_with.{f}")))
        {
            if let Some(v) = self.default(&key) {
                out.insert(key, v);
            }
        }
        out.extend(self.database.clone());
        if let Some(f) = &self.file {
            out.extend(f.entries().map(|(k, v, _)| (k, v.to_owned())));
        }
        out
    }

    /// The stored form of values given on a command line. One value is kept
    /// as is, so `a;b` is a list. Several are escaped so that they read back.
    pub fn encode(values: &[String]) -> Option<String> {
        match values {
            [] => None,
            [one] => Some(escape(one, false)),
            many => Some(many.iter().map(|v| escape(v, true) + ";").collect()),
        }
    }

    /// Checks that a key can be set at all.
    pub fn check_key(key: &str) -> Result<()> {
        split_key(key)?;
        if key.starts_with("built_with.") {
            return Err(Error::msg(format!("Error: read only option: {key}")));
        }
        match key.strip_prefix("index.header.") {
            Some(p) if p.starts_with(|c: char| c.is_ascii_lowercase()) => Err(Error::msg(
                "Error: user defined prefix must not start with a-z",
            )),
            _ => Ok(()),
        }
    }

    /// Checks that a key can be stored in the database. Settings that say where
    /// things are belong in the file: a dump is data, possibly someone else's,
    /// and must not be able to choose which hooks run.
    pub fn check_database_key(key: &str) -> Result<()> {
        Self::check_key(key)?;
        if key.starts_with("database.") {
            return Err(Error::msg(format!(
                "Error: {key} can only be set in the config file"
            )));
        }
        Ok(())
    }

    /// Refuses a value that would make later commands fail.
    pub fn check_database_value(key: &str, value: &str) -> Result<()> {
        let c = Config {
            file: None,
            path: None,
            database: [(key.to_owned(), value.to_owned())].into(),
            env: Env::default(),
        };
        match key {
            "new.ignore" => crate::scan::Ignore::new(&c.list(key)).map(|_| ()),
            "index.as_text" => c.index_config().map(|_| ()),
            "maildir.synchronize_flags" => c.boolean(key).map(|_| ()),
            _ => Ok(()),
        }
    }

    /// Uses the settings stored in the database, below those of the file.
    pub fn use_database(&mut self, mut stored: BTreeMap<String, String>) {
        stored.retain(|k, _| Self::check_database_key(k).is_ok());
        self.database = stored;
    }

    /// Sets a key in the file, or removes it if `values` is empty, and saves.
    pub fn set(&mut self, key: &str, values: &[String]) -> Result<()> {
        self.set_all(&[(key, values.to_vec())])
    }

    /// Like [`Config::set`] for several keys, saved in one step.
    pub fn set_all(&mut self, settings: &[(&str, Vec<String>)]) -> Result<()> {
        let (Some(file), Some(path)) = (&mut self.file, &self.path) else {
            return Err(Error::msg("Error: no config file to change."));
        };
        for (key, values) in settings {
            Self::check_key(key)?;
            file.set(key, Self::encode(values).as_deref())?;
        }
        let mut text = file.lines.join("\n");
        text.push('\n');
        // People keep the real file elsewhere, among their dotfiles (CFG-3).
        let target = match std::fs::canonicalize(path) {
            Ok(p) => p,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => path.to_owned(),
            Err(e) => return Err(Error::Io(path.to_owned(), e)),
        };
        write_atomically(&target, text.as_bytes())
    }

    /// Resolves the mail root and index location (§3.3).
    pub fn paths(&self) -> Result<Paths> {
        let home = self.env.home();
        let absolute = |p: PathBuf| -> Result<PathBuf> {
            if p.is_absolute() {
                Ok(p)
            } else {
                Ok(self.env.home()?.join(p))
            }
        };
        let configured = |k: &str| self.file_value(k).map(unescape).filter(|v| !v.is_empty());
        let xdg = || {
            let base = self
                .env
                .path("XDG_DATA_HOME")
                .or_else(|| Some(home.as_ref().ok()?.join(".local/share")))?;
            Some(base.join("notmuch").join(profile(&self.env))).filter(|p| p.is_dir())
        };
        let database = if let Some(p) = self.env.path("NOTMUCH_DATABASE") {
            p
        } else if let Some(p) = configured("database.path") {
            absolute(p.into())?
        } else if let Some(p) = xdg() {
            p
        } else if let Some(p) = self.env.path("MAILDIR") {
            p
        } else {
            self.env.home()?.join("mail")
        };
        let mail_root = match configured("database.mail_root") {
            Some(p) => absolute(p.into())?,
            None => database.clone(),
        };
        let split = mail_root != database && !database.join(".notmuch").is_dir();
        let index_dir = if split {
            database.clone()
        } else {
            database.join(".notmuch")
        };
        let hook_dir = match configured("database.hook_dir") {
            Some(p) => absolute(p.into())?,
            None => {
                let base = self
                    .env
                    .path("XDG_CONFIG_HOME")
                    .or_else(|| Some(home.as_ref().ok()?.join(".config")));
                base.map(|b| b.join("notmuch").join(profile(&self.env)).join("hooks"))
                    .filter(|p| p.is_absolute() && p.is_dir())
                    .unwrap_or_else(|| index_dir.join("hooks"))
            }
        };
        Ok(Paths {
            mail_root,
            database,
            index_dir,
            hook_dir,
        })
    }

    /// Settings that affect what is indexed.
    pub fn index_config(&self) -> Result<IndexConfig> {
        let compile = |p: String| {
            Regex::new(&p)
                .map_err(|e| Error::msg(format!("Error: bad regex in index.as_text: {e}")))
        };
        Ok(IndexConfig {
            user_headers: self
                .all()
                .iter()
                .filter_map(|(k, v)| {
                    Some((k.strip_prefix("index.header.")?.to_owned(), unescape(v)))
                })
                .collect(),
            as_text: self
                .list("index.as_text")
                .into_iter()
                .map(compile)
                .collect::<Result<_>>()?,
        })
    }
}

fn profile(env: &Env) -> OsString {
    env.get("NOTMUCH_PROFILE")
        .unwrap_or(OsStr::new("default"))
        .to_owned()
}

fn dotfile(env: &Env) -> OsString {
    let mut name = OsString::from(".notmuch-config");
    if let Some(p) = env.get("NOTMUCH_PROFILE") {
        name.push(".");
        name.push(p);
    }
    name
}

/// What `setup` fills in.
const TEMPLATE: &str = "\
# Configuration of notmuch and notmuchmore. Lists are separated by ';'.

[database]
# The top-level directory of the mail. Relative paths start at $HOME.

[user]
# name, primary_email, and other_email (a list): used when writing replies.

[new]
# tags: a list of tags for new messages.
# ignore: a list of file and directory names, or /regexes/, to skip.

[search]
# exclude_tags: a list of tags whose messages searches leave out, unless the
# search names the tag.

[maildir]
# synchronize_flags: whether tags and the flags in maildir file names follow
# each other (draft, flagged, passed, replied, unread).
synchronize_flags=true
";

fn find_file(env: &Env) -> Result<PathBuf> {
    if let Some(p) = env.path("NOTMUCH_CONFIG") {
        return Ok(p);
    }
    let home = env.home()?;
    let xdg = env
        .path("XDG_CONFIG_HOME")
        .unwrap_or_else(|| home.join(".config"));
    [
        xdg.join("notmuch").join(profile(env)).join("config"),
        home.join(dotfile(env)),
    ]
    .into_iter()
    .find(|p| p.is_file())
    .ok_or_else(|| Error::msg("Error: cannot load config file."))
}

/// Replaces a file in one step. A symlink is replaced, not followed: in a
/// directory that others can write, it could lead to any file of the user's.
pub fn write_atomically(path: &Path, data: &[u8]) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let target = path;
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let failed = |e| Error::Io(target.to_owned(), e);
    let (tmp, mut file) = new_file(dir, target.file_name().unwrap_or_default()).map_err(failed)?;
    let mut write = || -> std::io::Result<()> {
        // Someone else's file must not decide who can read this one.
        if let Ok(meta) = std::fs::symlink_metadata(target)
            && meta.is_file()
            && meta.uid() == file.metadata()?.uid()
        {
            file.set_permissions(meta.permissions())?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        std::fs::rename(&tmp, target)?;
        std::fs::File::open(dir)?.sync_all()
    };
    write().map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        failed(e)
    })
}

/// Creates a private file that did not exist, so that nobody who can write to
/// a shared directory can prepare a link or a readable file in its place.
fn new_file(dir: &Path, name: &OsStr) -> std::io::Result<(PathBuf, std::fs::File)> {
    use std::os::unix::fs::OpenOptionsExt;
    let pid = std::process::id();
    let mut n = 0;
    loop {
        let mut tmp = name.to_owned();
        tmp.push(format!(".tmp{pid}.{n}"));
        let tmp = dir.join(tmp);
        let mut options = std::fs::OpenOptions::new();
        match options.write(true).create_new(true).mode(0o600).open(&tmp) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            r => return Ok((tmp, r?)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Home(tempfile::TempDir);
    impl Home {
        fn new() -> Self {
            Home(tempfile::tempdir().unwrap())
        }
        fn p(&self, s: &str) -> PathBuf {
            self.0.path().join(s)
        }
        fn write(&self, name: &str, text: &str) -> PathBuf {
            let p = self.p(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p
        }
        fn env(&self, vars: &[(&str, &Path)]) -> Env {
            let mut m = HashMap::from([(OsString::from("HOME"), self.0.path().into())]);
            m.extend(
                vars.iter()
                    .map(|(k, v)| (OsString::from(k), v.as_os_str().to_owned())),
            );
            Env(m)
        }
        fn load(&self, vars: &[(&str, &Path)]) -> Result<Config> {
            Config::load(None, self.env(vars))
        }
    }
    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn file_search_order() {
        let h = Home::new();
        assert!(h.load(&[]).is_err());
        let which = |c: Result<Config>| c.unwrap().get("a.k").unwrap();
        h.write(".notmuch-config", "[a]\nk=dot\n");
        assert_eq!(which(h.load(&[])), "dot");
        h.write(".notmuch-config.work", "[a]\nk=dotwork\n");
        assert_eq!(
            which(h.load(&[("NOTMUCH_PROFILE", Path::new("work"))])),
            "dotwork"
        );
        h.write(".config/notmuch/default/config", "[a]\nk=xdg\n");
        assert_eq!(which(h.load(&[])), "xdg");
        let f = h.write("elsewhere", "[a]\nk=env\n");
        assert_eq!(which(h.load(&[("NOTMUCH_CONFIG", &f)])), "env");
        let o = h.write("opt", "[a]\nk=opt\n");
        assert_eq!(
            which(Config::load(
                Some(o.as_os_str()),
                h.env(&[("NOTMUCH_CONFIG", &f)])
            )),
            "opt"
        );
        assert_eq!(
            Config::load(Some(OsStr::new("")), h.env(&[]))
                .unwrap()
                .get("a.k"),
            None
        );
    }

    #[test]
    fn locations() {
        let h = Home::new();
        h.write(".notmuch-config", "[x]\n");
        let paths = |v: &[(&str, &Path)]| h.load(v).unwrap().paths().unwrap();
        assert_eq!(paths(&[]).index_dir, h.p("mail/.notmuch"));
        assert_eq!(
            paths(&[("MAILDIR", Path::new("/m"))]).mail_root,
            Path::new("/m")
        );
        std::fs::create_dir_all(h.p(".local/share/notmuch/default")).unwrap();
        assert_eq!(paths(&[]).database, h.p(".local/share/notmuch/default"));
        h.write(".notmuch-config", "[database]\npath=Mail\n");
        assert_eq!(paths(&[]).index_dir, h.p("Mail/.notmuch"));
        assert_eq!(
            paths(&[("NOTMUCH_DATABASE", Path::new("/d"))]).database,
            Path::new("/d")
        );
        h.write(".notmuch-config", "[database]\npath=idx\nmail_root=Mail\n");
        let p = paths(&[]);
        assert_eq!((p.mail_root, p.index_dir), (h.p("Mail"), h.p("idx")));
    }

    #[test]
    fn precedence() {
        let h = Home::new();
        h.write(".notmuch-config", "[new]\ntags=a; b ;\n");
        let mut c = h.load(&[]).unwrap();
        c.database.insert("new.tags".into(), "db".into());
        c.database
            .insert("search.exclude_tags".into(), "spam".into());
        assert_eq!(c.list("new.tags"), ["a", "b"]);
        assert_eq!(c.list("search.exclude_tags"), ["spam"]);
        assert!(c.boolean("maildir.synchronize_flags").unwrap());
        assert_eq!(c.autocommit().unwrap(), 8000);
        assert_eq!(c.get("built_with.sexp_queries").as_deref(), Some("true"));
    }

    #[test]
    fn set_preserves_comments() {
        let h = Home::new();
        let text = "# top\n[new]\n# about tags\ntags=a\n\n[user]\nname=N\n";
        let p = h.write(".notmuch-config", text);
        let mut c = h.load(&[]).unwrap();
        c.set("new.tags", &strings(&["x", "y"])).unwrap();
        c.set("new.ignore", &strings(&["tmp"])).unwrap();
        c.set("query.q", &strings(&["tag:a and b=c"])).unwrap();
        c.set("user.name", &[]).unwrap();
        assert_eq!(
            std::fs::read_to_string(p).unwrap(),
            "# top\n[new]\n# about tags\ntags=x;y;\nignore=tmp\n\n[user]\n\n[query]\nq=tag:a and b=c\n"
        );
        assert_eq!(
            h.load(&[]).unwrap().get("query.q").as_deref(),
            Some("tag:a and b=c")
        );
        for bad in [
            "nodot",
            "a.",
            ".b",
            "a.b\nc",
            "built_with.compact",
            "index.header.list",
        ] {
            assert!(c.set(bad, &strings(&["v"])).is_err(), "{bad}");
        }
    }

    #[test]
    fn set_through_symlink() {
        let h = Home::new();
        let real = h.write("dotfiles/nm", "[a]\nk=1\n");
        std::os::unix::fs::symlink(&real, h.p(".notmuch-config")).unwrap();
        h.load(&[]).unwrap().set("a.k", &strings(&["2"])).unwrap();
        assert!(h.p(".notmuch-config").is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "[a]\nk=2\n");
        assert_eq!(std::fs::read_dir(h.p("dotfiles")).unwrap().count(), 1);
    }

    #[test]
    fn semicolon_value_round_trips() {
        let h = Home::new();
        h.write(".notmuch-config", "[a]\n");
        let mut c = h.load(&[]).unwrap();
        let odd = strings(&["a", " b;c", "d\\;e", "f\\", "\\.g$", "h\ni"]);
        c.set("a.list", &odd).unwrap();
        c.set("a.one", &strings(&["x;y"])).unwrap();
        let c = h.load(&[]).unwrap();
        assert_eq!(c.list("a.list"), odd);
        assert_eq!(c.show("a.one"), ["x", "y"]);
    }

    #[test]
    fn regex_in_ignore_survives() {
        assert_eq!(
            split_list(".git;/.*[.]skip$/;/\\.bak$/"),
            [".git", "/.*[.]skip$/", "/\\.bak$/"]
        );
    }

    #[test]
    fn parse_errors() {
        let h = Home::new();
        for bad in ["k=v\n", "[a]\njunk\n", "[a\nk=v\n"] {
            h.write(".notmuch-config", bad);
            assert!(h.load(&[]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn database_settings_cannot_move_things() {
        let h = Home::new();
        h.write(".notmuch-config", "[database]\npath=Mail\n");
        let mut c = h.load(&[]).unwrap();
        let before = c.paths().unwrap().hook_dir;
        c.use_database(BTreeMap::from([
            ("database.hook_dir".into(), "/evil".into()),
            ("query.x".into(), "tag:x".into()),
        ]));
        assert_eq!(c.paths().unwrap().hook_dir, before);
        assert_ne!(c.get("database.hook_dir").unwrap(), "/evil");
        assert_eq!(c.get("query.x").unwrap(), "tag:x");
        assert!(Config::check_database_key("database.hook_dir").is_err());
    }

    #[test]
    fn atomic_write_is_private_and_ignores_planted_files() {
        use std::os::unix::fs::PermissionsExt;
        let h = Home::new();
        let victim = h.write("victim", "keep");
        let planted = h.p(&format!("out.tmp{}.0", std::process::id()));
        std::os::unix::fs::symlink(&victim, &planted).unwrap();
        write_atomically(&h.p("out"), b"secret").unwrap();
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        let mode = |p: &str| std::fs::metadata(h.p(p)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("out"), 0o600);
        std::fs::set_permissions(h.p("out"), std::fs::Permissions::from_mode(0o644)).unwrap();
        write_atomically(&h.p("out"), b"again").unwrap();
        assert_eq!(mode("out"), 0o644);
    }
}

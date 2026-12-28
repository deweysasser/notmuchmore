//! The `new` command: find changed files and bring the index up to date (§6).
//!
//! Parser threads turn files into documents; this thread writes them. Files
//! are written in scan order, so results do not depend on timing.

use crate::config::Config;
use crate::error::{Error, Result, harmless};
use crate::message::{self, Doc, IndexConfig};
use crate::scan::Seen;
use crate::store::{Added, MessageId, Removed, Store, Tag, Tx, files_of, next_stale, tags_of};
use crate::text::Tokenizer;
use crate::{hooks, maildir, scan};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// How often a running job checks for waiting writers (TXN-9).
const YIELD_CHECK: Duration = Duration::from_millis(20);
const MAX_THREADS: usize = 8;
/// Parsed messages waiting to be written, per thread.
const WINDOW: usize = 64;
/// How much text to read for one message with many different copies.
const MAX_REBUILD: usize = 4 * crate::text::MAX_TEXT;
/// How many different copies of one message to index.
const MAX_COPIES: usize = 1000;
/// How often to rescan when files move while we look.
const MAX_PASSES: usize = 3;

#[derive(Default)]
#[allow(clippy::struct_excessive_bools)] // command-line flags
pub struct NewOptions {
    pub quiet: bool,
    pub verbose: bool,
    pub no_hooks: bool,
    pub full_scan: bool,
    /// Allow removing everything when the mail root is empty (NEW-10).
    pub allow_empty: bool,
    /// Set from a signal handler to stop cleanly.
    pub interrupt: Arc<AtomicBool>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Files in the store, on the first run only.
    pub found: Option<usize>,
    pub processed: usize,
    pub added: usize,
    pub removed: usize,
    pub renamed: usize,
    /// Files or directories that could not be read.
    pub errors: usize,
    pub interrupted: bool,
}

pub(crate) enum Parsed {
    Doc(Box<Doc>),
    NotMail,
    /// Gone since the scan, probably renamed (TXN-13).
    Vanished,
    Failed(String),
}

pub(crate) fn read(path: &Path, cfg: &IndexConfig, tok: &mut Tokenizer) -> Parsed {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Parsed::Vanished,
        Err(e) => return Parsed::Failed(e.to_string()),
    };
    // One bad message must not end the run (IDX-4), whatever the cause.
    match catch_unwind(AssertUnwindSafe(|| message::parse(&bytes, cfg, tok))) {
        Ok(Some(doc)) => Parsed::Doc(Box::new(doc)),
        Ok(None) => Parsed::NotMail,
        Err(_) => Parsed::Failed("internal error while parsing".into()),
    }
}

/// Runs work on several threads and yields the results in order. At most
/// `window` results exist at once, however slow the next one is.
struct Pipeline<T> {
    results: Receiver<(usize, T)>,
    /// Each result taken allows one more to be made. Dropping this ends the
    /// workers.
    permits: Sender<()>,
    early: BTreeMap<usize, T>,
    next: usize,
}

impl<T: Send> Pipeline<T> {
    fn start<'s, S>(
        scope: &'s std::thread::Scope<'s, '_>,
        threads: usize,
        window: usize,
        count: usize,
        init: impl Fn() -> S + Send + Copy + 's,
        work: impl Fn(&mut S, usize) -> T + Send + Clone + 's,
    ) -> Self
    where
        T: 's,
    {
        let (send, results) = crossbeam_channel::bounded(window);
        let (permits, allowed) = crossbeam_channel::bounded(window);
        for _ in 0..window {
            permits.send(()).expect("room for every permit");
        }
        let claimed = Arc::new(AtomicUsize::new(0));
        for _ in 0..threads {
            let (send, allowed, claimed, work) =
                (send.clone(), allowed.clone(), claimed.clone(), work.clone());
            scope.spawn(move || {
                let mut state = init();
                // The permit comes first, so that the lowest index not yet
                // done always belongs to a worker that can finish it.
                while allowed.recv().is_ok() {
                    let i = claimed.fetch_add(1, Ordering::Relaxed);
                    if i >= count || send.send((i, work(&mut state, i))).is_err() {
                        break;
                    }
                }
            });
        }
        Pipeline {
            results,
            permits,
            early: BTreeMap::new(),
            next: 0,
        }
    }

    /// The next result, or `None` if it is not ready within [`YIELD_CHECK`].
    fn next(&mut self) -> Result<Option<T>> {
        let deadline = Instant::now() + YIELD_CHECK;
        loop {
            if let Some(v) = self.early.remove(&self.next) {
                self.next += 1;
                // Fails only when no worker is left to need it.
                let _ = self.permits.try_send(());
                return Ok(Some(v));
            }
            match self.results.recv_deadline(deadline) {
                Ok((i, v)) => {
                    self.early.insert(i, v);
                }
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Error::msg("Error: a parser thread stopped unexpectedly."));
                }
            }
        }
    }
}

struct Job<'a> {
    root: PathBuf,
    index: IndexConfig,
    new_tags: BTreeSet<Tag>,
    sync_flags: bool,
    /// Messages with a file more or less, whose tags have to follow. Done once
    /// for each batch, as a message can have thousands of files.
    resync: BTreeSet<MessageId>,
    autocommit: u64,
    options: &'a NewOptions,
    report: Report,
    /// Directories to look at again next time.
    unfinished: HashSet<Vec<u8>>,
    /// The `new.ignore` setting, to notice a change.
    ignored: String,
    /// A file could not be read in this pass.
    failed: bool,
}

/// Runs `new`, hooks included.
pub fn run(
    config: &mut Config,
    config_path: Option<&Path>,
    options: &NewOptions,
) -> Result<Report> {
    let paths = config.paths()?;
    if !paths.mail_root.is_dir() {
        return Err(Error::msg(format!(
            "Error: mail directory {} does not exist.",
            paths.mail_root.display()
        )));
    }
    let hook_dir = paths.hook_dir;
    if !options.no_hooks {
        hooks::run(&hook_dir, "pre-new", config_path)?;
    }
    let first = !Store::exists(&paths.index_dir);
    let mut store = Store::create(&paths.index_dir)?;
    config.use_database(store.config()?);
    let ignore = scan::Ignore::new(&config.list("new.ignore"))?;
    let ignored = config.list("new.ignore").join("\n");
    // What was ignored left no record, so only a full scan can find it.
    let full = options.full_scan || store.ignored()?.is_some_and(|old| old != ignored);
    let mut job = Job {
        root: paths.mail_root,
        index: config.index_config()?,
        new_tags: config.new_tags(),
        resync: BTreeSet::new(),
        sync_flags: config.boolean("maildir.synchronize_flags")?,
        autocommit: config.autocommit()?,
        options,
        report: Report::default(),
        unfinished: HashSet::new(),
        ignored,
        failed: false,
    };
    for pass in 1..=MAX_PASSES {
        let found = store.read(|c| scan::scan(c, &job.root, &ignore, full))?;
        if pass == 1 {
            job.report.found = first.then_some(found.files);
            if first && !options.quiet {
                println!("Found {} total files (that's not much mail).", found.files);
            }
            refuse_empty(&store, &job, options)?;
        }
        job.report.errors = found.errors.len();
        for e in found.errors.iter().filter(|_| pass == 1) {
            eprintln!("Warning: {e}");
        }
        if job.pass(&mut store, &found)? || job.report.interrupted {
            break;
        }
        std::thread::sleep(YIELD_CHECK);
    }
    let report = job.report;
    if !options.no_hooks && report.errors == 0 && !report.interrupted {
        hooks::run(&hook_dir, "post-new", config_path)?;
    }
    Ok(report)
}

/// An empty mail root usually means a file system is not mounted (NEW-10).
fn refuse_empty(store: &Store, job: &Job, options: &NewOptions) -> Result<()> {
    let has_files: bool =
        store.read(|c| Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM file)", [], |r| r.get(0))?))?;
    let empty = std::fs::read_dir(&job.root)
        .map_err(|e| Error::Io(job.root.clone(), e))?
        .flatten()
        .all(|e| e.file_name() == ".notmuch");
    if has_files && empty && !options.allow_empty {
        return Err(Error::msg(format!(
            "Error: {} is empty, but the database is not. Is it mounted?\n\
             To remove all messages and their tags from the database, use --allow-empty.",
            job.root.display()
        )));
    }
    Ok(())
}

impl Job<'_> {
    fn interrupted(&self) -> bool {
        self.options.interrupt.load(Ordering::Relaxed)
    }

    /// Applies one scan. Returns whether another would not find more to do.
    fn pass(&mut self, store: &mut Store, found: &scan::Scan) -> Result<bool> {
        self.unfinished.clear();
        self.failed = false;
        // All additions come first: a moved file must join its message before
        // the old name goes, or the message and its tags would go too (NEW-4).
        self.add_all(store, &found.added)?;
        if self.interrupted() {
            self.report.interrupted = true;
            return Ok(false);
        }
        // A missing file may be the one that could not be read, or one that
        // moved while we looked. When in doubt, a message stays.
        let hidden = found.hidden || self.failed;
        let doubt = hidden || found.moves_possible(&self.root);
        let settled = self.remove_all(store, found, doubt)? && self.update_stale(store, doubt)?;
        if self.report.interrupted {
            return Ok(false);
        }
        store.write(|tx| {
            // While a removal is put off, its directory record has to stay,
            // and its parent has to be looked at again to find it.
            for dir in found.gone_dirs.iter().filter(|_| settled) {
                tx.remove_dir(dir)?;
            }
            for dir in &found.listed {
                let done = settled && !self.unfinished.contains(&dir.path);
                tx.set_dir_mtime(&dir.path, dir.settled_mtime().filter(|_| done))?;
            }
            for dir in &found.unread {
                tx.set_dir_mtime(dir, None)?;
            }
            tx.set_ignored(&self.ignored)
        })?;
        if hidden && !settled {
            eprintln!(
                "Warning: some missing messages were kept, because not everything could be read."
            );
        }
        Ok(settled || hidden)
    }

    fn add_all(&mut self, store: &mut Store, files: &[Seen]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let threads = std::thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(MAX_THREADS);
        let (root, index) = (self.root.clone(), self.index.clone());
        std::thread::scope(|scope| {
            let parse =
                |tok: &mut Tokenizer, i: usize| read(&files[i].path.under(&root), &index, tok);
            let parsed = Pipeline::start(
                scope,
                threads,
                WINDOW * threads,
                files.len(),
                Tokenizer::new,
                parse,
            );
            // `parsed` moves in, so an error drops it and ends the parsers
            // instead of leaving them blocked (TXN-14).
            self.write_all(store, files, parsed)
        })
    }

    fn write_all(
        &mut self,
        store: &mut Store,
        files: &[Seen],
        mut parsed: Pipeline<Parsed>,
    ) -> Result<()> {
        let mut done = 0;
        while done < files.len() && !self.interrupted() {
            store.write(|tx| {
                let mut in_batch = 0;
                let mut checked = Instant::now();
                while done < files.len() {
                    if let Some(p) = parsed.next()? {
                        self.add_one(tx, &files[done], p)?;
                        done += 1;
                        in_batch += 1;
                        if self.interrupted()
                            || (self.autocommit > 0 && in_batch >= self.autocommit)
                        {
                            break;
                        }
                    }
                    if checked.elapsed() >= YIELD_CHECK {
                        if self.interrupted() || tx.wanted() {
                            break;
                        }
                        checked = Instant::now();
                    }
                }
                self.sync_tags(tx)
            })?;
        }
        Ok(())
    }

    fn add_one(&mut self, tx: &mut Tx, seen: &Seen, parsed: Parsed) -> Result<()> {
        let file = &seen.path;
        let path = file.under(&self.root);
        self.report.processed += 1;
        if self.options.verbose && !self.options.quiet {
            println!("{}", path.display());
        }
        let doc = match parsed {
            Parsed::Doc(doc) => doc,
            Parsed::NotMail => {
                eprintln!(
                    "Note: Ignoring non-mail file: {}",
                    harmless(&path.display().to_string())
                );
                if seen.known {
                    tx.replace_file(file, None)?;
                }
                return Ok(());
            }
            Parsed::Vanished => {
                self.unfinished.insert(file.dir.clone());
                return Ok(());
            }
            Parsed::Failed(why) => {
                eprintln!("Warning: {}: {why}", harmless(&path.display().to_string()));
                self.report.errors += 1;
                self.failed = true;
                self.unfinished.insert(file.dir.clone());
                return Ok(());
            }
        };
        if seen.known && tx.replace_file(file, Some(&doc))? {
            return tx.set_stamp(file, seen.stamp);
        }
        match tx.add_file(file, &doc)? {
            Added::Known => {}
            Added::New(msg) => {
                self.report.added += 1;
                let mut tags = self.new_tags.clone();
                add_content_tags(&doc, &mut tags);
                if self.sync_flags {
                    let keep = tags.clone();
                    maildir::apply_flags(std::slice::from_ref(file), true, &keep, &mut tags);
                }
                tx.set_tags(msg, &tags)?;
            }
            Added::Duplicate(msg) => {
                let mut tags = tags_of(tx, msg)?;
                add_content_tags(&doc, &mut tags);
                tx.set_tags(msg, &tags)?;
                self.resync.insert(msg);
            }
        }
        if seen.stamp != 0 {
            tx.set_stamp(file, seen.stamp)?;
        }
        Ok(())
    }

    fn sync_tags(&mut self, tx: &mut Tx) -> Result<()> {
        let changed = std::mem::take(&mut self.resync);
        for msg in changed.into_iter().filter(|_| self.sync_flags) {
            let mut tags = tags_of(tx, msg)?;
            maildir::apply_flags(&files_of(tx, msg)?, false, &BTreeSet::new(), &mut tags);
            tx.set_tags(msg, &tags)?;
        }
        Ok(())
    }

    /// Removes what is gone. Returns whether nothing had to be put off.
    fn remove_all(&mut self, store: &mut Store, found: &scan::Scan, doubt: bool) -> Result<bool> {
        if found.removed.is_empty() {
            return Ok(true);
        }
        let mut settled = true;
        let mut rest = found.removed.iter().peekable();
        while rest.peek().is_some() {
            if self.interrupted() {
                self.report.interrupted = true;
                break;
            }
            store.write(|tx| {
                let mut in_batch = 0;
                let mut checked = Instant::now();
                for file in rest.by_ref() {
                    let back = file.under(&self.root).symlink_metadata().is_ok();
                    if back || (doubt && tx.is_last_file(file)? == Some(true)) {
                        self.unfinished.insert(file.dir.clone());
                        settled = false;
                        continue;
                    }
                    match tx.remove_file(file)? {
                        Removed::Message => self.report.removed += 1,
                        Removed::File(msg) => {
                            self.report.renamed += 1;
                            self.resync.insert(msg);
                        }
                        Removed::Unknown => {}
                    }
                    in_batch += 1;
                    if self.autocommit > 0 && in_batch >= self.autocommit {
                        break;
                    }
                    if checked.elapsed() >= YIELD_CHECK {
                        if self.interrupted() || tx.wanted() {
                            break;
                        }
                        checked = Instant::now();
                    }
                }
                self.sync_tags(tx)
            })?;
        }
        Ok(settled)
    }

    /// Brings the text of messages up to date whose files changed, once for
    /// all changes, and removes those without files. This includes any left
    /// by an earlier run. Returns whether nothing had to be put off.
    fn update_stale(&mut self, store: &mut Store, doubt: bool) -> Result<bool> {
        let mut tok = Tokenizer::new();
        let mut settled = true;
        let mut last = 0;
        while store.read(|c| next_stale(c, last))?.is_some() {
            if self.interrupted() {
                self.report.interrupted = true;
                return Ok(false);
            }
            store.write(|tx| {
                let mut checked = Instant::now();
                while let Some(msg) = next_stale(tx, last)? {
                    last = msg;
                    if tx.has_files(msg)? {
                        rebuild(tx, &self.root, &self.index, msg, &mut tok)?;
                    } else if doubt {
                        settled = false;
                    } else {
                        tx.remove_message(msg)?;
                        self.report.removed += 1;
                    }
                    if checked.elapsed() >= YIELD_CHECK {
                        if self.interrupted() || tx.wanted() {
                            break;
                        }
                        checked = Instant::now();
                    }
                }
                Ok(())
            })?;
        }
        Ok(settled)
    }
}

/// The files of one message.
pub(crate) enum Copies {
    /// Those that differ, in order. `all` is false if there were too many.
    Read { docs: Vec<Doc>, all: bool },
    /// One of them could not be read, so the message may have more text.
    Unreadable,
}

pub(crate) fn copies(
    tx: &Tx,
    root: &Path,
    index: &IndexConfig,
    msg: MessageId,
    tok: &mut Tokenizer,
) -> Result<Copies> {
    let mid: String = tx.query_row("SELECT mid FROM message WHERE id = ?", [msg], |r| r.get(0))?;
    let mut docs: Vec<Doc> = Vec::new();
    let mut hashes = HashSet::new();
    let mut size = 0;
    for f in files_of(tx, msg)? {
        match read(&f.under(root), index, tok) {
            // Another message under this name is for the next scan to sort out.
            Parsed::Doc(d) if d.mid == mid && hashes.insert(d.hash) => {
                size += d.columns.iter().map(String::len).sum::<usize>();
                docs.push(*d);
                if size > MAX_REBUILD || docs.len() == MAX_COPIES {
                    return Ok(Copies::Read { docs, all: false });
                }
            }
            // One that vanished has probably been renamed. The next scan finds it,
            // but as nothing new, so the message has to stay stale until then.
            Parsed::Failed(_) | Parsed::Vanished => return Ok(Copies::Unreadable),
            _ => {}
        }
    }
    Ok(Copies::Read { docs, all: true })
}

/// Indexes a message again from its files, and returns what was in them. If one cannot be read, keeps the
/// old text and leaves the message stale, to try again next time.
pub(crate) fn rebuild(
    tx: &mut Tx,
    root: &Path,
    index: &IndexConfig,
    msg: MessageId,
    tok: &mut Tokenizer,
) -> Result<Vec<Doc>> {
    match copies(tx, root, index, msg, tok)? {
        Copies::Read { docs, all } => {
            // The files left out may have links too.
            if all && !docs.is_empty() {
                tx.relink(msg, &docs)?;
            }
            tx.replace_text(msg, &docs)?;
            Ok(docs)
        }
        Copies::Unreadable => Ok(Vec::new()),
    }
}

pub(crate) fn add_content_tags(doc: &Doc, tags: &mut BTreeSet<Tag>) {
    for (on, tag) in [
        (doc.attachment, "attachment"),
        (doc.signed, "signed"),
        (doc.encrypted, "encrypted"),
    ] {
        if on {
            tags.insert(tag.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Env;
    use std::ffi::{OsStr, OsString};
    use std::os::unix::ffi::OsStrExt;

    struct Mail(tempfile::TempDir, Config);

    impl Mail {
        fn new() -> Self {
            Self::with("")
        }
        fn with(extra: &str) -> Self {
            let d = tempfile::tempdir().unwrap();
            let root = d.path().join("mail");
            for sub in ["in/cur", "in/new", "in/tmp"] {
                std::fs::create_dir_all(root.join(sub)).unwrap();
            }
            let file = d.path().join("config");
            std::fs::write(
                &file,
                format!("[database]\npath={}\n{extra}", root.display()),
            )
            .unwrap();
            let env = Env([(OsString::from("HOME"), d.path().into())].into());
            let c = Config::load(Some(file.as_os_str()), env).unwrap();
            Mail(d, c)
        }
        fn root(&self) -> PathBuf {
            self.0.path().join("mail")
        }
        fn put(&self, path: &str, id: &str, body: &str) {
            let text = format!("From: a@x\nSubject: s\nMessage-ID: <{id}@x>\n\n{body}\n");
            std::fs::write(self.root().join(path), text).unwrap();
        }
        fn mv(&self, a: &str, b: &str) {
            std::fs::rename(self.root().join(a), self.root().join(b)).unwrap();
        }
        fn rm(&self, p: &str) {
            std::fs::remove_file(self.root().join(p)).unwrap();
        }
        fn run_with(&mut self, o: NewOptions) -> Result<Report> {
            run(&mut self.1, None, &NewOptions { quiet: true, ..o })
        }
        fn new_mail(&mut self) -> Report {
            self.run_with(NewOptions::default()).unwrap()
        }
        fn store(&self) -> Store {
            Store::open(&self.root().join(".notmuch")).unwrap()
        }
        /// `id: tags` for each message.
        fn dump(&self) -> Vec<String> {
            self.store()
                .read(|c| {
                    let mut q =
                        c.prepare("SELECT id, mid FROM message WHERE ghost = 0 ORDER BY mid")?;
                    let rows: Vec<(i64, String)> = q
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<rusqlite::Result<_>>()?;
                    rows.into_iter()
                        .map(|(id, mid)| {
                            let tags = tags_of(c, id)?;
                            let tags: Vec<_> =
                                tags.iter().map(|t| String::from_utf8_lossy(t)).collect();
                            Ok(format!(
                                "{}: {}",
                                mid.trim_end_matches("@x"),
                                tags.join(" ")
                            ))
                        })
                        .collect()
                })
                .unwrap()
        }
        fn hits(&self, word: &str) -> i64 {
            let q = format!("\"{word}\x1f\"");
            self.store()
                .read(|c| {
                    Ok(
                        c.query_row("SELECT count(*) FROM fts WHERE fts MATCH ?", [q], |r| {
                            r.get(0)
                        })?,
                    )
                })
                .unwrap()
        }
        fn tag(&self, id: &str, tags: &[&str]) {
            let tags = tags.iter().map(|t| t.as_bytes().to_owned()).collect();
            let mut s = self.store();
            s.write(|tx| {
                let m = crate::store::find(tx, &format!("{id}@x"))?.unwrap();
                tx.set_tags(m, &tags)
            })
            .unwrap();
        }
    }

    #[test]
    fn first_run_and_new_tags() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,S", "a", "alpha");
        m.put("in/new/2", "b", "beta");
        m.put("in/tmp/3", "c", "skipped");
        std::fs::write(m.root().join("in/cur/junk"), "not mail").unwrap();
        let r = m.new_mail();
        assert_eq!(
            (r.found, r.processed, r.added, r.errors),
            (Some(3), 3, 2, 0)
        );
        assert_eq!(m.dump(), ["a: inbox", "b: inbox unread"]);
        let r = m.new_mail();
        assert_eq!((r.found, r.added, r.removed), (None, 0, 0));
    }

    #[test]
    fn rename_keeps_tags_and_follows_flags() {
        let mut m = Mail::new();
        m.put("in/new/1", "a", "alpha");
        m.new_mail();
        m.tag("a", &["mine", "unread"]);
        m.mv("in/new/1", "in/cur/1:2,FS");
        let r = m.new_mail();
        assert_eq!((r.added, r.removed, r.renamed), (0, 0, 1));
        assert_eq!(m.dump(), ["a: flagged mine"]);
        assert_eq!(m.hits("alpha"), 1);
        // The whole folder moves.
        m.mv("in", "elsewhere");
        let r = m.new_mail();
        assert_eq!((r.added, r.removed, r.renamed), (0, 0, 1));
        assert_eq!(m.dump(), ["a: flagged mine"]);
    }

    #[test]
    fn removal_and_duplicates() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "alpha");
        m.put("in/cur/2:2,F", "a", "beta");
        m.put("in/cur/3:2,", "b", "gamma");
        m.new_mail();
        assert_eq!(m.dump(), ["a: flagged inbox unread", "b: inbox unread"]);
        assert_eq!((m.hits("alpha"), m.hits("beta")), (1, 1));
        m.rm("in/cur/2:2,F");
        m.rm("in/cur/3:2,");
        let r = m.new_mail();
        assert_eq!((r.removed, r.renamed), (1, 1));
        assert_eq!(
            (m.hits("alpha"), m.hits("beta"), m.hits("gamma")),
            (1, 0, 0)
        );
        assert_eq!(m.dump(), ["a: inbox unread"]);
    }

    #[test]
    fn unchanged_directories_are_skipped() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "x");
        let old = SystemTimes::ago(100);
        let dirs = ["", "in", "in/cur", "in/new"];
        m.new_mail();
        for d in &dirs {
            old.set(&m.root().join(d));
        }
        m.new_mail();
        // Hidden from the scan: the directory still has the stored mtime.
        m.put("in/cur/2:2,", "b", "x");
        for d in &dirs {
            old.set(&m.root().join(d));
        }
        assert_eq!(m.new_mail().added, 0);
        let full = NewOptions {
            full_scan: true,
            ..NewOptions::default()
        };
        assert_eq!(m.run_with(full).unwrap().added, 1);
    }

    struct SystemTimes(std::time::SystemTime);
    impl SystemTimes {
        fn ago(secs: u64) -> Self {
            SystemTimes(std::time::SystemTime::now() - Duration::from_secs(secs))
        }
        fn set(&self, dir: &Path) {
            std::fs::File::open(dir)
                .unwrap()
                .set_modified(self.0)
                .unwrap();
        }
    }

    #[test]
    fn move_during_scan_keeps_tags() {
        let mut m = Mail::new();
        m.put("in/new/1", "a", "alpha");
        m.new_mail();
        m.tag("a", &["precious"]);
        // As if `cur` was listed before the move and `new` after it.
        let (store, root) = (m.store(), m.root());
        std::thread::sleep(Duration::from_millis(30));
        let mut found = store
            .read(|c| scan::scan(c, &root, &scan::Ignore::default(), true))
            .unwrap();
        m.mv("in/new/1", "in/cur/1:2,S");
        found.removed.push(crate::store::tests::file("in/new", "1"));
        let options = NewOptions::default();
        let mut job = Job {
            resync: BTreeSet::new(),
            root,
            index: IndexConfig::default(),
            new_tags: BTreeSet::new(),
            sync_flags: true,
            autocommit: 0,
            options: &options,
            report: Report::default(),
            unfinished: HashSet::new(),
            ignored: String::new(),
            failed: false,
        };
        let mut store = store;
        assert!(!job.pass(&mut store, &found).unwrap());
        assert_eq!(job.report.removed, 0);
        drop(store);
        assert_eq!(m.new_mail().renamed, 1);
        assert_eq!(m.dump(), ["a: precious"]);
    }

    #[test]
    fn empty_root_is_refused() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "x");
        m.new_mail();
        std::fs::remove_dir_all(m.root().join("in")).unwrap();
        assert!(m.run_with(NewOptions::default()).is_err());
        assert_eq!(m.dump().len(), 1);
        let o = NewOptions {
            allow_empty: true,
            ..NewOptions::default()
        };
        assert_eq!(m.run_with(o).unwrap().removed, 1);
    }

    #[test]
    fn broken_symlink_and_loop_do_not_abort() {
        use std::os::unix::fs::symlink;
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "x");
        m.put("in/new/2", "b", "x");
        m.new_mail();
        symlink("/nonexistent", m.root().join("in/cur/broken")).unwrap();
        symlink("..", m.root().join("in/loop")).unwrap();
        m.rm("in/cur/1:2,");
        m.rm("in/new/2");
        m.put("in/cur/3:2,", "c", "x");
        let r = m.new_mail();
        assert_eq!((r.added, r.errors), (1, 2));
        // Only the directory with the broken link keeps its missing file.
        assert_eq!(m.dump(), ["a: inbox unread", "c: inbox unread"]);
    }

    #[test]
    fn ignore_rules() {
        let mut m = Mail::with("[new]\nignore=skipdir;/[.]skip$/\n");
        std::fs::create_dir_all(m.root().join("skipdir")).unwrap();
        m.put("skipdir/1", "a", "x");
        m.put("in/cur/2.skip", "b", "x");
        m.put("in/cur/3", "c", "x");
        std::os::unix::fs::symlink("/nonexistent", m.root().join("in/bad.skip")).unwrap();
        let r = m.new_mail();
        assert_eq!((r.added, r.errors), (1, 0));
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "APFS refuses names that aren't UTF-8")]
    fn non_utf8_name() {
        let mut m = Mail::new();
        let name = OsStr::from_bytes(b"in/cur/\xff\n1:2,S");
        std::fs::write(m.root().join(name), "From: a@x\nMessage-ID: <a>\n\nx").unwrap();
        assert_eq!(m.new_mail().added, 1);
        assert_eq!(
            m.new_mail(),
            Report {
                processed: 0,
                ..Report::default()
            }
        );
        std::fs::remove_file(m.root().join(name)).unwrap();
        assert_eq!(m.new_mail().removed, 1);
    }

    #[test]
    fn writer_error_does_not_hang() {
        let mut m = Mail::new();
        m.new_mail();
        m.store()
            .write(|tx| Ok(tx.execute_batch("DROP TABLE tag")?))
            .unwrap();
        for i in 0..2000 {
            m.put(&format!("in/cur/{i}"), &format!("m{i}"), "x");
        }
        assert!(m.run_with(NewOptions::default()).is_err());
    }

    #[test]
    fn interrupted_run_resumes() {
        let mut m = Mail::new();
        for i in 0..50 {
            m.put(&format!("in/cur/{i}"), &format!("m{i}"), "x");
        }
        let stop = Arc::new(AtomicBool::new(true));
        let r = m
            .run_with(NewOptions {
                interrupt: stop,
                ..NewOptions::default()
            })
            .unwrap();
        assert!(r.interrupted && r.added < 50);
        m.new_mail();
        assert_eq!(m.dump().len(), 50);
    }

    #[test]
    fn hooks_run_and_can_write() {
        use std::os::unix::fs::PermissionsExt;
        let mut m = Mail::new();
        let dir = m.root().join(".notmuch/hooks");
        std::fs::create_dir_all(&dir).unwrap();
        let hook = |name: &str, text: &str| {
            let p = dir.join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{text}\n")).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        hook(
            "post-new",
            &format!("touch {}", m.0.path().join("ran").display()),
        );
        m.new_mail();
        assert!(m.0.path().join("ran").exists());
        hook("pre-new", "exit 3");
        assert!(m.run_with(NewOptions::default()).is_err());
        assert!(
            m.run_with(NewOptions {
                no_hooks: true,
                ..NewOptions::default()
            })
            .is_ok()
        );
    }

    #[test]
    fn many_copies_of_one_message() {
        let mut m = Mail::new();
        m.new_mail();
        // Whatever writes a message's text sets its date as well.
        m.store()
            .write(|tx| {
                Ok(tx.execute_batch(
                    "CREATE TABLE written(msg);
                     CREATE TRIGGER written AFTER UPDATE OF ts ON message
                     BEGIN INSERT INTO written VALUES(new.id); END;",
                )?)
            })
            .unwrap();
        for i in 0..100 {
            m.put(&format!("in/cur/{i}"), "same", &format!("copy{i}"));
        }
        m.new_mail();
        let written: i64 = m
            .store()
            .read(|c| Ok(c.query_row("SELECT count(*) FROM written", [], |r| r.get(0))?))
            .unwrap();
        // For the first copy, and once for all the others.
        assert_eq!(written, 2);
        assert_eq!(
            (m.hits("copy0"), m.hits("copy99"), m.dump().len()),
            (1, 1, 1)
        );
    }

    #[test]
    fn hooks_only_from_the_hook_directory() {
        use std::os::unix::fs::PermissionsExt;
        // An empty setting must not mean "look in $PATH or here".
        let mut m = Mail::with("hook_dir=\n");
        let dir = m.root().join(".notmuch/hooks");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("pre-new"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(dir.join("pre-new"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        assert!(
            m.run_with(NewOptions::default()).is_err(),
            "falls back to the default directory"
        );
        assert!(hooks::run(Path::new(""), "true", None).is_err());
        assert!(hooks::run(Path::new("rel"), "true", None).is_err());
    }

    #[test]
    fn slow_message_does_not_let_others_pile_up() {
        let (window, files) = (16, 2000);
        let peak = AtomicUsize::new(0);
        let out = in_order(4, window, files, |i, ahead| {
            peak.fetch_max(ahead, Ordering::Relaxed);
            if i == 0 {
                std::thread::sleep(Duration::from_millis(100));
            }
            i
        });
        assert_eq!(out, (0..files).collect::<Vec<_>>());
        assert!(peak.load(Ordering::Relaxed) <= window, "{peak:?}");
    }

    /// Drives [`Pipeline`] and returns what came out, in order.
    fn in_order(
        threads: usize,
        window: usize,
        n: usize,
        work: impl Fn(usize, usize) -> usize + Sync,
    ) -> Vec<usize> {
        let written = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let mut p = Pipeline::start(
                scope,
                threads,
                window,
                n,
                || (),
                |(), i| work(i, i.saturating_sub(written.load(Ordering::Relaxed))),
            );
            let mut out = Vec::new();
            while out.len() < n {
                if let Some(v) = p.next().unwrap() {
                    out.push(v);
                    written.fetch_add(1, Ordering::Relaxed);
                }
            }
            out
        })
    }

    fn mode(m: &Mail, path: &str, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(m.root().join(path), mode).unwrap();
    }

    /// Makes every folder look old, so that `new` trusts its mtime.
    fn settle(m: &mut Mail) {
        // Always the same time, or the folders would look changed.
        let old = SystemTimes(std::time::UNIX_EPOCH + Duration::from_secs(1_000_000_000));
        let mut dirs = vec![m.root()];
        while let Some(d) = dirs.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                if e.file_type().unwrap().is_dir() && e.file_name() != ".notmuch" {
                    dirs.push(e.path());
                }
            }
            if std::fs::File::open(&d).is_ok() {
                old.set(&d);
            }
        }
    }

    #[test]
    fn unreadable_new_folder_is_found_later() {
        let mut m = Mail::new();
        m.new_mail(); // Creating the index changes the root's mtime.
        std::fs::create_dir_all(m.root().join("sub/cur")).unwrap();
        m.put("sub/cur/1:2,", "a", "x");
        mode(&m, "sub", 0);
        settle(&mut m);
        assert_eq!(m.new_mail().errors, 1);
        mode(&m, "sub", 0o755);
        settle(&mut m);
        assert_eq!(m.new_mail().added, 1);
    }

    #[test]
    fn unreadable_file_is_read_later() {
        let mut m = Mail::new();
        m.new_mail();
        m.put("in/cur/1:2,", "a", "x");
        mode(&m, "in/cur/1:2,", 0);
        settle(&mut m);
        assert_eq!(m.new_mail().errors, 1);
        mode(&m, "in/cur/1:2,", 0o644);
        assert_eq!(m.new_mail().added, 1);
    }

    #[test]
    fn nothing_is_forgotten_while_something_is_unreadable() {
        let mut m = Mail::new();
        for d in ["old/cur", "arch/cur"] {
            std::fs::create_dir_all(m.root().join(d)).unwrap();
        }
        m.put("in/cur/1:2,S", "a", "x");
        m.put("old/cur/2:2,S", "b", "x");
        m.new_mail();
        m.tag("a", &["precious"]);
        m.tag("b", &["dear"]);
        // The new name cannot be read; the whole old folder goes.
        m.mv("in/cur/1:2,S", "arch/cur/1:2,FS");
        m.mv("old/cur/2:2,S", "in/cur/2:2,S");
        std::fs::remove_dir_all(m.root().join("old")).unwrap();
        mode(&m, "arch/cur/1:2,FS", 0);
        let r = m.new_mail();
        assert_eq!((r.removed, r.renamed), (0, 1));
        assert_eq!(m.dump(), ["a: precious", "b: dear"]);
        // Nor can the folder it moved to.
        mode(&m, "arch/cur/1:2,FS", 0o644);
        mode(&m, "arch", 0);
        assert_eq!(m.new_mail().removed, 0);
        assert_eq!(m.new_mail().removed, 0);
        mode(&m, "arch", 0o755);
        settle(&mut m);
        m.new_mail();
        assert_eq!(m.dump(), ["a: flagged precious", "b: dear"]);
        // What had to wait is done once everything can be read.
        m.rm("arch/cur/1:2,FS");
        assert_eq!(m.new_mail().removed, 1);
    }

    #[test]
    fn unreadable_folder_keeps_its_tags() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,S", "a", "x");
        m.new_mail();
        m.tag("a", &["precious"]);
        mode(&m, "in/cur", 0);
        assert_eq!(m.new_mail().removed, 0);
        mode(&m, "in/cur", 0o755);
        m.new_mail();
        assert_eq!(m.dump(), ["a: precious"]);
    }

    #[test]
    fn names_reused_for_other_messages() {
        let mut m = Mail::new();
        std::fs::create_dir_all(m.root().join("mh")).unwrap();
        for (n, id) in [("1", "x"), ("2", "y"), ("3", "z"), ("4", "w")] {
            m.put(&format!("mh/{n}"), id, &format!("body{id}"));
        }
        m.new_mail();
        for id in ["x", "y", "z", "w"] {
            m.tag(id, &[&format!("tag{id}")]);
        }
        // Packed after a removal, as MH does.
        m.rm("mh/1");
        m.mv("mh/2", "mh/1");
        m.mv("mh/3", "mh/2");
        m.mv("mh/4", "mh/3");
        let r = m.new_mail();
        assert_eq!((r.added, r.removed), (0, 1));
        assert_eq!(m.dump(), ["w: tagw", "y: tagy", "z: tagz"]);
        assert_eq!(
            (m.hits("bodyx"), m.hits("bodyy"), m.hits("bodyw")),
            (0, 1, 1)
        );
        // Two trade places.
        m.mv("mh/1", "mh/t");
        m.mv("mh/2", "mh/1");
        m.mv("mh/t", "mh/2");
        let r = m.new_mail();
        assert_eq!((r.added, r.removed), (0, 0));
        assert_eq!(m.dump(), ["w: tagw", "y: tagy", "z: tagz"]);
        // Edited in place.
        m.put("mh/1", "z", "longer edited text");
        m.new_mail();
        assert_eq!((m.hits("bodyz"), m.hits("edited")), (0, 1));
        assert_eq!(m.dump(), ["w: tagw", "y: tagy", "z: tagz"]);
    }

    #[test]
    fn mail_no_longer_ignored_is_found() {
        let mut m = Mail::with("[new]\nignore=skipme\n");
        m.new_mail();
        std::fs::create_dir_all(m.root().join("skipme")).unwrap();
        m.put("skipme/1", "a", "x");
        settle(&mut m);
        assert_eq!(m.new_mail().added, 0);
        let file = m.0.path().join("config");
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::write(&file, text.replace("ignore=skipme", "")).unwrap();
        let env = Env([(OsString::from("HOME"), m.0.path().into())].into());
        m.1 = Config::load(Some(file.as_os_str()), env).unwrap();
        assert_eq!(m.new_mail().added, 1);
    }

    #[test]
    fn flags_mean_nothing_without_synchronization() {
        let mut m = Mail::with("[maildir]\nsynchronize_flags=false\n");
        m.put("in/cur/1:2,", "a", "x");
        m.new_mail();
        m.tag("a", &["mine", "unread"]);
        m.mv("in/cur/1:2,", "in/cur/1:2,FS");
        m.new_mail();
        assert_eq!(m.dump(), ["a: mine unread"]);
    }

    #[test]
    fn second_copy_adds_its_content_tags() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,S", "a", "x");
        m.new_mail();
        std::fs::write(
            m.root().join("in/cur/2:2,S"),
            "From: a@x\nMessage-ID: <a@x>\nContent-Disposition: attachment; filename=f\n\nx",
        )
        .unwrap();
        m.new_mail();
        assert_eq!(m.dump(), ["a: attachment inbox"]);
    }

    #[test]
    fn flag_rename_never_takes_over_another_messages_file() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "x", "x");
        m.put("in/cur/1:2,S", "y", "x");
        m.new_mail();
        m.rm("in/cur/1:2,S");
        let mut s = m.store();
        let root = m.root();
        s.write(|tx| {
            let x = crate::store::find(tx, "x@x")?.unwrap();
            tx.set_tags(x, &BTreeSet::new())?;
            maildir::sync_files(tx, &root, x, &BTreeSet::new())
        })
        .unwrap();
        let y = s.read(|c| files_of(c, crate::store::find(c, "y@x")?.unwrap()));
        assert_eq!(y.unwrap().len(), 1);
    }

    #[test]
    fn a_folder_that_just_changed_is_looked_at_again() {
        // Its mtime may not move for a second change in the same tick.
        let mut m = Mail::new();
        m.new_mail();
        m.put("in/cur/1:2,", "a", "x");
        let now = SystemTimes::ago(0);
        let dirs = ["", "in", "in/cur"].map(|d| m.root().join(d));
        for d in &dirs {
            now.set(d);
        }
        assert_eq!(m.new_mail().added, 1);
        m.put("in/cur/2:2,", "b", "x");
        for d in &dirs {
            now.set(d);
        }
        assert_eq!(m.new_mail().added, 1);
    }

    #[test]
    fn a_file_that_came_back_is_not_removed() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "x");
        m.new_mail();
        let (mut store, root) = (m.store(), m.root());
        std::thread::sleep(Duration::from_millis(30));
        let mut found = store
            .read(|c| scan::scan(c, &root, &scan::Ignore::default(), true))
            .unwrap();
        found
            .removed
            .push(crate::store::tests::file("in/cur", "1:2,"));
        let options = NewOptions::default();
        let mut job = Job {
            resync: BTreeSet::new(),
            root,
            index: IndexConfig::default(),
            new_tags: BTreeSet::new(),
            sync_flags: true,
            autocommit: 0,
            options: &options,
            report: Report::default(),
            unfinished: HashSet::new(),
            ignored: String::new(),
            failed: false,
        };
        assert!(!job.pass(&mut store, &found).unwrap());
        assert_eq!(m.dump().len(), 1);
    }

    #[test]
    fn text_left_out_of_date_is_fixed_by_the_next_run() {
        let mut m = Mail::new();
        m.put("in/cur/1:2,", "a", "alpha");
        m.new_mail();
        // As if killed after adding a second file but before its text.
        m.store()
            .write(|tx| {
                tx.execute("DELETE FROM fts", [])?;
                Ok(tx.execute("UPDATE message SET stale = 1", [])?)
            })
            .unwrap();
        assert_eq!(m.hits("alpha"), 0);
        m.new_mail();
        assert_eq!(m.hits("alpha"), 1);
    }
}

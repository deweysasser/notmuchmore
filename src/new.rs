//! The `new` command: find changed files and bring the index up to date (§6).
//!
//! Parser threads turn files into documents; this thread writes them. Files
//! are written in scan order, so results do not depend on timing.

use crate::config::Config;
use crate::error::{Error, Result};
use crate::message::{self, Doc, IndexConfig};
use crate::store::{Added, FilePath, MessageId, Removed, Store, Tag, Tx, files_of, tags_of};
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
/// How often to rescan when files move while we look.
const MAX_PASSES: usize = 3;

#[derive(Default)]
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

enum Parsed {
    Doc(Box<Doc>),
    NotMail,
    /// Gone since the scan, probably renamed (TXN-13).
    Vanished,
    Failed(String),
}

fn read(path: &Path, cfg: &IndexConfig, tok: &mut Tokenizer) -> Parsed {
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
    autocommit: u64,
    options: &'a NewOptions,
    report: Report,
    /// Directories to look at again next time.
    unfinished: HashSet<Vec<u8>>,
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
    let mut job = Job {
        root: paths.mail_root,
        index: config.index_config()?,
        new_tags: config
            .list("new.tags")
            .into_iter()
            .map(String::into_bytes)
            .collect(),
        sync_flags: config.boolean("maildir.synchronize_flags")?,
        autocommit: config.autocommit()?,
        options,
        report: Report::default(),
        unfinished: HashSet::new(),
    };
    for pass in 1..=MAX_PASSES {
        let found = store.read(|c| scan::scan(c, &job.root, &ignore, options.full_scan))?;
        if pass == 1 {
            job.report.found = first.then_some(found.files);
            if first && !options.quiet {
                println!(
                    "Found {} total files{}.",
                    found.files,
                    if found.files < 100 {
                        " (that's not much mail)"
                    } else {
                        ""
                    }
                );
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

    /// Applies one scan. Returns whether it settled everything.
    fn pass(&mut self, store: &mut Store, found: &scan::Scan) -> Result<bool> {
        self.unfinished.clear();
        // All additions come first: a moved file must join its message before
        // the old name goes, or the message and its tags would go too (NEW-4).
        self.add_all(store, &found.added)?;
        if self.interrupted() {
            self.report.interrupted = true;
            return Ok(false);
        }
        let settled = self.remove_all(store, found)?;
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
            Ok(())
        })?;
        Ok(settled)
    }

    fn add_all(&mut self, store: &mut Store, files: &[FilePath]) -> Result<()> {
        if files.is_empty() {
            return Ok(());
        }
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(MAX_THREADS);
        let (root, index) = (self.root.clone(), self.index.clone());
        std::thread::scope(|scope| {
            let parse = |tok: &mut Tokenizer, i: usize| read(&files[i].under(&root), &index, tok);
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
        files: &[FilePath],
        mut parsed: Pipeline<Parsed>,
    ) -> Result<()> {
        let mut tok = Tokenizer::new();
        let mut done = 0;
        while done < files.len() && !self.interrupted() {
            store.write(|tx| {
                let mut merge = BTreeSet::new();
                let mut in_batch = 0;
                let mut checked = Instant::now();
                while done < files.len() {
                    if let Some(p) = parsed.next()? {
                        self.add_one(tx, &files[done], p, &mut merge)?;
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
                // Once per batch rather than per file, so that many copies of
                // one message do not cost quadratic time.
                for msg in merge {
                    self.rebuild(tx, msg, &mut tok)?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn add_one(
        &mut self,
        tx: &mut Tx,
        file: &FilePath,
        parsed: Parsed,
        merge: &mut BTreeSet<MessageId>,
    ) -> Result<()> {
        let path = file.under(&self.root);
        self.report.processed += 1;
        if self.options.verbose && !self.options.quiet {
            println!("{}", path.display());
        }
        let doc = match parsed {
            Parsed::Doc(doc) => doc,
            Parsed::NotMail => {
                eprintln!("Note: Ignoring non-mail file: {}", path.display());
                return Ok(());
            }
            Parsed::Vanished => {
                self.unfinished.insert(file.dir.clone());
                return Ok(());
            }
            Parsed::Failed(why) => {
                eprintln!("Warning: {}: {why}", path.display());
                self.report.errors += 1;
                self.unfinished.insert(file.dir.clone());
                return Ok(());
            }
        };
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
                self.sync_tags(tx, msg)?;
                merge.insert(msg);
            }
        }
        Ok(())
    }

    fn sync_tags(&self, tx: &mut Tx, msg: MessageId) -> Result<()> {
        if self.sync_flags {
            let mut tags = tags_of(tx, msg)?;
            maildir::apply_flags(&files_of(tx, msg)?, false, &BTreeSet::new(), &mut tags);
            tx.set_tags(msg, &tags)?;
        }
        Ok(())
    }

    /// Indexes a message again from whichever of its files can be read.
    fn rebuild(&self, tx: &mut Tx, msg: MessageId, tok: &mut Tokenizer) -> Result<()> {
        let docs: Vec<Doc> = files_of(tx, msg)?
            .iter()
            .filter_map(|f| match read(&f.under(&self.root), &self.index, tok) {
                Parsed::Doc(d) => Some(*d),
                _ => None,
            })
            .collect();
        tx.replace_text(msg, &docs)
    }

    /// Removes what is gone. Returns whether nothing had to be put off.
    fn remove_all(&mut self, store: &mut Store, found: &scan::Scan) -> Result<bool> {
        if found.removed.is_empty() {
            return Ok(true);
        }
        let moving = found.moves_possible(&self.root);
        let mut tok = Tokenizer::new();
        let mut settled = true;
        let mut rest = found.removed.iter().peekable();
        while rest.peek().is_some() {
            if self.interrupted() {
                self.report.interrupted = true;
                break;
            }
            store.write(|tx| {
                let mut merge = BTreeSet::new();
                let mut checked = Instant::now();
                for file in rest.by_ref() {
                    let back = file.under(&self.root).symlink_metadata().is_ok();
                    if back || (moving && tx.is_last_file(file)? == Some(true)) {
                        self.unfinished.insert(file.dir.clone());
                        settled = false;
                        continue;
                    }
                    match tx.remove_file(file)? {
                        Removed::Message => self.report.removed += 1,
                        Removed::File(msg) => {
                            self.report.renamed += 1;
                            self.sync_tags(tx, msg)?;
                            merge.insert(msg);
                        }
                        Removed::Unknown => {}
                    }
                    if checked.elapsed() >= YIELD_CHECK {
                        if tx.wanted() {
                            break;
                        }
                        checked = Instant::now();
                    }
                }
                for msg in merge {
                    self.rebuild(tx, msg, &mut tok)?;
                }
                Ok(())
            })?;
        }
        Ok(settled)
    }
}

fn add_content_tags(doc: &Doc, tags: &mut BTreeSet<Tag>) {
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
        dirs.iter().for_each(|d| old.set(&m.root().join(d)));
        m.new_mail();
        // Hidden from the scan: the directory still has the stored mtime.
        m.put("in/cur/2:2,", "b", "x");
        dirs.iter().for_each(|d| old.set(&m.root().join(d)));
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
            root,
            index: IndexConfig::default(),
            new_tags: BTreeSet::new(),
            sync_flags: true,
            autocommit: 0,
            options: &options,
            report: Report::default(),
            unfinished: HashSet::new(),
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
        for i in 0..1500 {
            m.put(&format!("in/cur/{i}"), "same", &format!("copy{i}"));
        }
        let start = Instant::now();
        m.new_mail();
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        assert_eq!(
            (m.hits("copy0"), m.hits("copy1499"), m.dump().len()),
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
}

//! A home directory with mail, and the real program run on it.

#![allow(dead_code)] // Each test program uses only some of this.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Home {
    dir: tempfile::TempDir,
}

impl Home {
    /// Mail in several folders, `n` messages in all.
    pub fn new(n: usize) -> Home {
        let h = Home {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::write(
            h.path().join(".notmuch-config"),
            "[database]\npath=mail\n[new]\ntags=new\n",
        )
        .unwrap();
        h.add(0..n);
        h
    }
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
    pub fn index(&self) -> PathBuf {
        self.path().join("mail/.notmuch/notmuchmore.db")
    }
    pub fn add(&self, ids: std::ops::Range<usize>) {
        for i in ids {
            let dir = self.path().join(format!("mail/f{}/cur", i % 5));
            std::fs::create_dir_all(&dir).unwrap();
            // Threads of ten; the reply can be found before its parent.
            let refs = if i % 10 > 0 {
                format!("References: <{}@x>\n", i - i % 10)
            } else {
                String::new()
            };
            let body = format!("common word{i} {}", "filler text here ".repeat(60));
            let text =
                format!("From: p{i} <p@x>\nSubject: s{i}\nMessage-ID: <{i}@x>\n{refs}\n{body}\n");
            std::fs::write(dir.join(format!("{i:06}:2,S")), text).unwrap();
        }
    }
    pub fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_notmuchmore"));
        c.args(args)
            .env_clear()
            .env("HOME", self.path())
            .current_dir(self.path());
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        c
    }
    /// Runs a command that must succeed, and returns its output.
    pub fn run(&self, args: &[&str]) -> String {
        let out = self.command(args).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{args:?}: {err}");
        String::from_utf8(out.stdout).unwrap()
    }
    pub fn count(&self, query: &str) -> usize {
        self.run(&["count", query]).trim().parse().unwrap()
    }
    /// SQLite's own check, and that the word index matches the messages.
    pub fn check(&self) {
        let c = rusqlite::Connection::open(self.index()).unwrap();
        fts5_pretok::register(&c).unwrap();
        let ok: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        let odd: i64 = c
            .query_row(
                "SELECT (SELECT count(*) FROM message m WHERE ghost = 0 AND NOT EXISTS(SELECT 1 FROM file WHERE msg = m.id))
                      + (SELECT count(*) FROM file WHERE msg NOT IN (SELECT id FROM message WHERE ghost = 0))
                      + (SELECT count(*) FROM tag WHERE msg NOT IN (SELECT id FROM message WHERE ghost = 0))",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(odd, 0, "messages, files and tags agree");
        assert_eq!(
            self.count("common"),
            self.count("*"),
            "every message has its words"
        );
    }
}

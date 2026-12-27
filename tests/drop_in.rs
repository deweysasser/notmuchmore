//! Commands that a program written for notmuch may call.

mod common;
use common::Home;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::Stdio;

fn mail(id: &str) -> String {
    format!("From: a@x\nSubject: s{id}\nMessage-ID: <{id}@y>\n\ncommon body\n")
}

/// Runs `insert` and returns its exit code and error output.
fn insert(h: &Home, args: &[&str], text: &str) -> (Option<i32>, String) {
    let args = [&["insert"], args].concat();
    let mut p = h.command(&args).stdin(Stdio::piped()).spawn().unwrap();
    // It may refuse before it reads.
    let _ = p.stdin.take().unwrap().write_all(text.as_bytes());
    let out = p.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.code(), err)
}

/// Mail files below a directory of the mail root.
fn files(h: &Home, dir: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![h.path().join("mail").join(dir)];
    while let Some(d) = todo.pop() {
        for e in std::fs::read_dir(d).into_iter().flatten() {
            let p = e.unwrap().path();
            match p.is_dir() {
                true if p.ends_with(".notmuch") => {}
                true => todo.push(p),
                false => found.push(p),
            }
        }
    }
    found
}

fn mode(p: &Path) -> u32 {
    p.metadata().unwrap().permissions().mode() & 0o777
}

/// Only an `inbox` maildir, and an index of it.
fn maildir() -> Home {
    let h = Home::new(0);
    for d in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(h.path().join("mail/inbox").join(d)).unwrap();
    }
    std::fs::write(
        h.path().join(".notmuch-config"),
        "[database]\npath=mail\n[new]\ntags=inbox;unread\n",
    )
    .unwrap();
    h.run(&["new"]);
    h
}

#[test]
fn insert_delivers_and_tags() {
    let h = maildir();
    let inbox = "--folder=inbox";
    assert_eq!(insert(&h, &[inbox, "+a", "-inbox"], &mail("1")).0, Some(0));
    assert_eq!(h.count("tag:a and tag:unread and not tag:inbox"), 1);
    let new = files(&h, "inbox/new");
    assert_eq!((new.len(), mode(&new[0])), (1, 0o600));

    // Flags for the tags, in `cur`.
    assert_eq!(
        insert(&h, &[inbox, "-unread", "+flagged"], &mail("2")).0,
        Some(0)
    );
    let cur = files(&h, "inbox/cur");
    assert!(cur[0].to_str().unwrap().ends_with(":2,FS"), "{cur:?}");

    // Another copy leaves the tags alone, but its text is found.
    let other = mail("1").replace("body", "different");
    assert_eq!(insert(&h, &[inbox, "+b"], &other).0, Some(0));
    assert_eq!((h.count("tag:b"), h.count("different")), (0, 1));

    let mbox = format!("From x@y Tue Dec  1 10:00:00 2026\n{}", mail("3"));
    assert_eq!(
        insert(&h, &["--folder=/inbox/", "--world-readable"], &mbox).0,
        Some(0)
    );
    let file = h.run(&["search", "--output=files", "id:3@y"]);
    let text = std::fs::read_to_string(file.trim()).unwrap();
    assert!(text.starts_with("X-Envelope-From: x@y Tue"), "{text}");
    assert_eq!(mode(Path::new(file.trim())), 0o644);

    // `new` finds everything as it is.
    assert!(h.run(&["new"]).contains("No new mail."));
    assert_eq!(files(&h, "inbox/tmp"), [] as [std::path::PathBuf; 0]);
    h.check();
}

#[test]
fn insert_creates_folders_only_if_asked() {
    let h = maildir();
    let (code, err) = insert(&h, &["--folder=a/b"], &mail("1"));
    assert!(code == Some(1) && err.contains("--create-folder"), "{err}");
    assert_eq!(
        insert(&h, &["--folder=a/b", "--create-folder"], &mail("1")).0,
        Some(0)
    );
    assert_eq!(h.count("folder:a/b"), 1);
    assert_eq!(mode(&h.path().join("mail/a/b/new")), 0o700);
    assert_eq!(
        insert(&h, &["--folder=../o", "--create-folder"], &mail("2")).0,
        Some(1)
    );
    assert!(!h.path().join("o").exists());
}

#[test]
fn insert_leaves_nothing_behind_when_it_fails() {
    let h = maildir();
    for (args, text) in [
        (&["--folder=inbox"][..], "not a message"),
        (&["--folder=inbox"], ""),
        (&["--folder=inbox", "+"], &mail("1")),
        (&["--folder=inbox", "word"], &mail("1")),
    ] {
        assert_eq!(insert(&h, args, text).0, Some(1), "{args:?}");
    }
    assert_eq!(files(&h, ""), [] as [std::path::PathBuf; 0]);
    assert_eq!(
        insert(&h, &["--folder=inbox", "--keep"], "not a message").0,
        Some(0)
    );
    assert_eq!(files(&h, "inbox/new").len(), 1);

    // Trouble that may pass: the mail server should try again.
    let new = h.path().join("mail/inbox/tmp");
    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(insert(&h, &["--folder=inbox"], &mail("1")).0, Some(75));
}

#[test]
fn a_hook_cannot_undo_a_delivery() {
    let h = maildir();
    let hooks = h.path().join("mail/.notmuch/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("post-insert");
    std::fs::write(&hook, "#!/bin/sh\ntouch ran; exit 3\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o700)).unwrap();
    let args = ["--folder=inbox", "--no-hooks"];
    assert_eq!(insert(&h, &args, &mail("1")), (Some(0), String::new()));
    assert!(!h.path().join("ran").exists());
    let (code, err) = insert(&h, &args[..1], &mail("2"));
    assert!(code == Some(0) && err.contains("post-insert"), "{err}");
    assert!(h.path().join("ran").exists());
    assert_eq!(h.count("*"), 2);
}

#[test]
fn reindex_applies_changes_and_keeps_tags() {
    let h = Home::new(10);
    h.run(&["new"]);
    h.run(&["tag", "+keep", "*"]);
    assert_eq!(h.run(&["count", "--output=threads", "*"]).trim(), "1");
    // Contents that changed under the same name, which `new` cannot see here.
    let file = h.path().join("mail/f1/cur/000001:2,S");
    let text = std::fs::read_to_string(&file).unwrap();
    let text = text
        .replace("References: <0@x>\n", "")
        .replace("word1", "novel");
    std::fs::write(&file, text).unwrap();
    let props = "#= 1@x index.decryption=failure mine=v\n";
    let mut p = h
        .command(&["restore"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin.take().unwrap().write_all(props.as_bytes()).unwrap();
    assert!(p.wait().unwrap().success());
    h.run(&["tag", "+keep", "*"]);

    h.run(&["reindex", "id:1@x"]);
    assert_eq!((h.count("novel"), h.count("word1")), (1, 0));
    assert_eq!(h.run(&["count", "--output=threads", "*"]).trim(), "2");
    assert_eq!(h.count("thread:{id:0@x}"), 9);
    assert_eq!(h.count("tag:keep"), 10);
    let dump = h.run(&["dump", "--include=properties"]);
    assert!(dump.contains("#= 1@x mine=v\n"), "{dump}");

    // Nothing to do changes no thread, and a missing file loses no message.
    std::fs::remove_file(h.path().join("mail/f2/cur/000002:2,S")).unwrap();
    let before = h.run(&["search", "--exclude=false", "*"]);
    let out = h.command(&["reindex", "*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(h.run(&["search", "--exclude=false", "*"]), before);
    assert!(!h.command(&["reindex"]).output().unwrap().status.success());
    h.check();
}

#[test]
fn compact_can_keep_a_copy() {
    let h = Home::new(300);
    h.run(&["new"]);
    let backup = h.path().join("backup");
    let arg = format!("--backup={}", backup.display());
    let out = h.run(&["compact", &arg]);
    assert!(out.ends_with("Done.\n"), "{out}");
    assert_eq!(mode(&backup), 0o700);
    assert_eq!(h.count("word7"), 1);
    h.check();
    assert_eq!(h.run(&["compact", "--quiet"]), "");
    // Never into a directory that is already there.
    assert!(
        !h.command(&["compact", &arg])
            .output()
            .unwrap()
            .status
            .success()
    );
    // The copy is a whole database.
    std::fs::rename(backup.join("notmuchmore.db"), h.index()).unwrap();
    h.check();
    assert_eq!(h.count("*"), 300);
}

#[test]
fn works_under_the_name_of_notmuch() {
    let h = Home::new(3);
    let bin = h.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let ours = env!("CARGO_BIN_EXE_notmuchmore");
    symlink(ours, bin.join("notmuch")).unwrap();
    for name in ["notmuch-hello", "notmuch-count"] {
        std::fs::write(
            bin.join(name),
            "#!/bin/sh\necho \"$@ ${NOTMUCH_CONFIG-none}\"; exit 7\n",
        )
        .unwrap();
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let run = |args: &[&str]| {
        let mut c = std::process::Command::new(bin.join("notmuch"));
        c.args(args).env_clear().env("HOME", h.path());
        let out = c
            .env("PATH", format!("{}:/bin:/usr/bin", bin.display()))
            .output()
            .unwrap();
        let text = String::from_utf8([out.stdout, out.stderr].concat()).unwrap();
        (out.status.code().unwrap(), text)
    };
    assert!(run(&["--version"]).1.starts_with("notmuch 0.40"));
    assert!(run(&[]).1.starts_with("There is no database yet."));
    run(&["new"]);
    assert!(run(&[]).1.contains(" 3 messages in 3 files"));
    assert_eq!(run(&["hello", "a", "--b"]), (7, "a --b none\n".into()));
    assert_eq!(run(&["--config=c", "hello"]), (7, " c\n".into()));
    assert_eq!(run(&["count", "*"]), (0, "3\n".into()));
    for unknown in ["none", "../bin/notmuch-hello", "status"] {
        let (code, text) = run(&[unknown]);
        assert!(code == 1 && text.contains("Unknown command"), "{text}");
    }
    assert!(run(&["search", "--help"]).1.starts_with("Usage:"));
    assert_eq!(run(&["search", "--uuid=wrong", "*"]).0, 1);
}

#[test]
fn asks_for_settings_when_there_are_none() {
    let h = Home::new(1);
    std::fs::remove_file(h.path().join(".notmuch-config")).unwrap();
    let mut p = h.command(&[]).stdin(Stdio::piped()).spawn().unwrap();
    p.stdin
        .take()
        .unwrap()
        .write_all(b"Me\nme@x\n\n\n\n\n")
        .unwrap();
    let out = p.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.run(&["new"]).contains("Added 1 new message"));
    assert_eq!(h.run(&["config", "get", "user.name"]), "Me\n");
}

/// A copy that is renamed while we work must not lose its text for good.
#[test]
fn a_copy_that_moves_keeps_its_text() {
    let h = maildir();
    let cur = h.path().join("mail/inbox/cur");
    let write = |name: &str, word: &str| {
        std::fs::write(cur.join(name), mail("1").replace("body", word)).unwrap();
    };
    write("a:2,", "first");
    write("b:2,", "second");
    h.run(&["new"]);
    assert_eq!(h.count("first and second"), 1);
    let args = ["reindex", "*"];

    std::fs::rename(cur.join("b:2,"), cur.join("b:2,S")).unwrap();
    assert_eq!(h.command(&args).output().unwrap().status.code(), Some(1));
    h.run(&["new"]);
    assert_eq!(h.count("first and second"), 1);

    std::fs::rename(cur.join("b:2,S"), cur.join("b:2,F")).unwrap();
    let third = mail("1").replace("body", "third");
    assert_eq!(insert(&h, &["--folder=inbox"], &third).0, Some(0));
    h.run(&["new"]);
    assert_eq!(h.count("first and second and third"), 1);
}

/// Ways to write a command that notmuch accepts.
#[test]
fn separators_and_spaced_options() {
    let h = Home::new(4);
    h.run(&["new"]);
    h.run(&["tag", "--", "+a", "id:1@x"]);
    h.run(&["tag", "--query", "sexp", "+b", "(id 1@x)"]);
    h.run(&["tag", "+c", "--", "id:1@x", "--", "id:2@x"]);
    h.run(&["tag", "--", "-c", "--", "id:2@x"]);
    assert_eq!(h.count("tag:a and tag:b and tag:c"), 1);
    assert_eq!(h.count("tag:c"), 1);
    assert_eq!(h.run(&["count", "--", "id:1@x", "--", "id:2@x"]), "2\n");
    assert!(h.run(&["show", "--decrypt", "id:1@x"]).contains("word1"));
    assert!(
        !h.command(&["new", "--decrypt=foo"])
            .status()
            .unwrap()
            .success()
    );
}

/// With this off, another program owns the file names.
#[test]
fn files_keep_their_names_without_flag_sync() {
    let h = maildir();
    let config = h.path().join(".notmuch-config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text + "[maildir]\nsynchronize_flags=false\n").unwrap();
    let file = h.path().join("mail/inbox/cur/1:2,");
    std::fs::write(&file, mail("1")).unwrap();
    h.run(&["new"]);
    h.run(&["tag", "-unread", "+flagged", "*"]);
    let mut p = h
        .command(&["restore"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin
        .take()
        .unwrap()
        .write_all(b"+replied -- id:1@y\n")
        .unwrap();
    assert!(p.wait().unwrap().success());
    assert_eq!(files(&h, "inbox/cur"), [file]);
    let args = ["--folder=inbox", "-unread", "+flagged"];
    assert_eq!(insert(&h, &args, &mail("2")).0, Some(0));
    assert_eq!(files(&h, "inbox/cur").len(), 1);
    let new = files(&h, "inbox/new");
    assert!(
        new.len() == 1 && !new[0].to_str().unwrap().contains(":2,"),
        "{new:?}"
    );
    assert_eq!(h.count("tag:flagged and not tag:unread"), 1);
}

#[test]
fn a_copy_that_cannot_be_read_keeps_its_text() {
    let h = maildir();
    let cur = h.path().join("mail/inbox/cur");
    std::fs::write(cur.join("a"), mail("1")).unwrap();
    std::fs::write(cur.join("b"), mail("1").replace("body", "extra")).unwrap();
    h.run(&["new"]);
    std::fs::set_permissions(cur.join("b"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(cur.join("b")).is_ok() {
        return; // root can read everything
    }
    assert_eq!(
        h.command(&["reindex", "*"]).output().unwrap().status.code(),
        Some(1)
    );
    assert_eq!(h.count("extra"), 1);
}

#[test]
fn a_database_error_asks_the_mail_server_to_try_again() {
    let h = maildir();
    let c = rusqlite::Connection::open(h.index()).unwrap();
    c.execute_batch(
        "CREATE TRIGGER boom BEFORE INSERT ON file BEGIN SELECT RAISE(ABORT, 'x'); END",
    )
    .unwrap();
    assert_eq!(insert(&h, &["--folder=inbox"], &mail("1")).0, Some(75));
    assert_eq!(files(&h, ""), [] as [std::path::PathBuf; 0]);
}

#[test]
fn show_marks_excluded_mail_and_reports_missing_files() {
    let h = Home::new(3);
    let config = h.path().join(".notmuch-config");
    let text = std::fs::read_to_string(&config).unwrap();
    std::fs::write(&config, text + "[search]\nexclude_tags=deleted\n").unwrap();
    h.run(&["new"]);
    h.run(&["tag", "+deleted", "id:1@x"]);
    let json = h.run(&["show", "--format=json", "id:0@x"]);
    assert_eq!(json.matches("\"excluded\": true").count(), 1, "{json}");
    let text = h.run(&["show", "--entire-thread=true", "id:0@x"]);
    assert_eq!(text.matches(" excluded:1 ").count(), 1, "{text}");

    std::fs::remove_file(h.path().join("mail/f2/cur/000002:2,S")).unwrap();
    let out = h.command(&["show", "*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("word0"));
}

#[test]
fn compact_waits_for_a_writer() {
    let h = Home::new(3);
    h.run(&["new"]);
    let lock = notmuchmore::lock::Lock::open(&h.path().join("mail/.notmuch")).unwrap();
    let guard = lock.acquire().unwrap();
    let mut p = h.command(&["compact", "--quiet"]).spawn().unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(p.try_wait().unwrap().is_none());
    drop(guard);
    assert!(p.wait().unwrap().success());
}

/// `new` may see a file before `insert` has stored its tags.
#[test]
fn insert_and_new_at_once() {
    let h = maildir();
    std::thread::scope(|s| {
        for part in 0..3 {
            let h = &h;
            s.spawn(move || {
                for i in 0..20 {
                    let text = mail(&format!("{part}-{i}")).replace("body", "common");
                    assert_eq!(insert(h, &["--folder=inbox", "+mine"], &text).0, Some(0));
                }
            });
        }
        s.spawn(|| {
            for _ in 0..40 {
                h.run(&["new", "--quiet"]);
            }
        });
    });
    assert_eq!((h.count("tag:mine"), h.count("*")), (60, 60));
    h.check();
}

#[test]
fn the_largest_part_of_a_thread_keeps_its_number() {
    let h = Home::new(4);
    h.run(&["new"]);
    let thread = |id: &str| h.run(&["search", "--output=threads", id]);
    let old = thread("id:0@x");
    let edit = |from: &str, to: &str| {
        let file = h.path().join("mail/f3/cur/000003:2,S");
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.contains(from));
        std::fs::write(&file, text.replace(from, to)).unwrap();
        h.run(&["reindex", "id:3@x"]);
    };
    edit("References: <0@x>\n", "");
    assert_eq!(["id:0@x", "id:1@x", "id:2@x"].map(thread), [&*old; 3]);
    assert_ne!(thread("id:3@x"), old);
    // The same links with another parent.
    let depth = || {
        let text = h.run(&["show", "--entire-thread=true", "id:3@x"]);
        let at = text.split("id:3@x depth:").nth(1).unwrap();
        at[..1].to_owned()
    };
    edit("Subject: s3\n", "Subject: s3\nReferences: <0@x> <1@x>\n");
    assert_eq!(depth(), "2");
    edit("<1@x>\n", "<1@x>\nIn-Reply-To: <0@x>\n");
    assert_eq!(depth(), "1");
}

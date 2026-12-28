//! The program as its users see it: exit codes, files on disk, and output.

mod common;
use common::Home;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::process::Stdio;

fn names(h: &Home, dir: &str) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(h.path().join("mail").join(dir))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

fn feed(h: &Home, args: &[&str], input: &str) -> (Option<i32>, String) {
    let mut p = h.command(args).stdin(Stdio::piped()).spawn().unwrap();
    p.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = p.wait_with_output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn tags_rename_every_copy() {
    let h = Home::new(1);
    let mail = h.path().join("mail");
    std::fs::create_dir_all(mail.join("b/new")).unwrap();
    std::fs::create_dir_all(mail.join("b/cur")).unwrap();
    std::fs::copy(mail.join("f0/cur/000000:2,S"), mail.join("b/new/copy")).unwrap();
    h.run(&["new"]);
    h.run(&["tag", "+flagged", "-unread", "id:0@x"]);
    assert_eq!(names(&h, "f0/cur"), ["000000:2,FS"]);
    assert_eq!(names(&h, "b/cur"), ["copy:2,FS"]);
    let files = h.run(&["search", "--output=files", "id:0@x"]);
    assert_eq!(files.lines().count(), 2);
    for f in files.lines() {
        assert!(std::path::Path::new(f).exists(), "{f}");
    }
    assert!(h.run(&["new"]).contains("No new mail."));
    // The same from a dump.
    assert_eq!(feed(&h, &["restore"], "+replied -- id:0@x\n").0, Some(0));
    assert_eq!(names(&h, "f0/cur"), ["000000:2,RS"]);
    assert_eq!(names(&h, "b/cur"), ["copy:2,RS"]);
    let out = h.run(&["new"]);
    assert!(out.contains("No new mail."), "{out}");
    assert!(!out.contains("rename"), "{out}");
}

#[test]
fn a_file_that_cannot_be_renamed_does_not_stop_a_tag_change() {
    let h = Home::new(3);
    h.run(&["new"]);
    std::fs::remove_file(h.path().join("mail/f0/cur/000000:2,S")).unwrap();
    h.run(&["tag", "+flagged", "*"]);
    assert_eq!(h.count("tag:flagged"), 3);
    assert_eq!(names(&h, "f2/cur"), ["000002:2,FS"]);
}

#[test]
fn batch_reports_bad_lines_and_applies_the_rest() {
    let h = Home::new(3);
    h.run(&["new"]);
    let (code, err) = feed(
        &h,
        &["tag", "--batch"],
        "+one -- id:0@x\n+bad\n+two -- tag:one\n+three -- date:nonsense\n+last -- id:2@x",
    );
    assert_eq!(code, Some(1), "{err}");
    assert_eq!(err.lines().count(), 2, "{err}");
    // A line sees the effect of the one before it.
    assert_eq!(h.count("tag:one tag:two and id:0@x"), 1);
    assert_eq!((h.count("tag:two"), h.count("tag:last")), (1, 1));
}

#[test]
fn batch_does_not_hold_the_lock_while_it_waits_for_input() {
    let h = Home::new(3);
    h.run(&["new"]);
    let mut p = h
        .command(&["tag", "--batch"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = p.stdin.take().unwrap();
    input.write_all(b"+slow -- id:0@x\n").unwrap();
    let start = std::time::Instant::now();
    while h.count("tag:slow") == 0 {
        assert!(start.elapsed().as_secs() < 10, "not applied until the end");
    }
    h.run(&["tag", "+other", "id:1@x"]);
    drop(input);
    assert!(p.wait().unwrap().success());
    assert_eq!(h.count("tag:slow tag:other"), 2);
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "no /dev/full")]
fn a_dump_that_cannot_be_written_fails() {
    let h = Home::new(3);
    h.run(&["new"]);
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let status = h.command(&["dump"]).stdout(full).status().unwrap();
    assert!(!status.success());
}

#[test]
fn a_tag_change_reaches_only_what_was_asked_for() {
    let h = Home::new(0);
    for (dir, id) in [
        ("in", "a"),
        ("in/sub", "b"),
        ("in-old", "c"),
        ("in.bak", "d"),
    ] {
        let dir = h.path().join("mail").join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let text = format!("From: a@x\nMessage-ID: <{id}@x>\n\nx\n");
        std::fs::write(dir.join("1"), text).unwrap();
    }
    h.run(&["new"]);
    h.run(&["tag", "+hit", "path:in/**"]);
    let hit = h.run(&[
        "search",
        "--output=messages",
        "--sort=oldest-first",
        "tag:hit",
    ]);
    let mut hit: Vec<&str> = hit.lines().collect();
    hit.sort_unstable();
    assert_eq!(hit, ["id:a@x", "id:b@x"]);
    // Nothing to look for, so nothing to change.
    for query in ["--", "not \"--\"", "not"] {
        let out = h.command(&["tag", "+all", "--", query]).output().unwrap();
        assert!(!out.status.success(), "{query}");
    }
    assert_eq!(h.count("tag:all"), 0);
    // Hidden from searches, but not from changes.
    h.run(&["config", "set", "search.exclude_tags", "hit"]);
    assert_eq!(h.count("*"), 2);
    h.run(&["tag", "+seen", "*"]);
    assert_eq!(h.count("tag:seen and tag:hit"), 2);
}

#[test]
fn the_wrong_index_is_refused() {
    let h = Home::new(1);
    h.run(&["new"]);
    let line = h.run(&["count", "--lastmod", "*"]);
    let uuid = line.split('\t').nth(1).unwrap();
    h.run(&[&format!("--uuid={uuid}"), "count", "*"]);
    let out = h.command(&["--uuid=other", "count", "*"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn sort_order() {
    let h = Home::new(0);
    std::fs::create_dir_all(h.path().join("mail/in")).unwrap();
    for (n, day) in [("a", 2), ("b", 3), ("c", 1)] {
        let text =
            format!("From: a@x\nMessage-ID: <{n}@x>\nDate: 0{day} Dec 2026 10:00:00 +0000\n\nx\n");
        std::fs::write(h.path().join("mail/in").join(n), text).unwrap();
    }
    h.run(&["new"]);
    let list = |sort: &str| h.run(&["search", "--output=messages", sort, "*"]);
    assert_eq!(list("--sort=newest-first"), "id:b@x\nid:a@x\nid:c@x\n");
    assert_eq!(list("--sort=oldest-first"), "id:c@x\nid:a@x\nid:b@x\n");
}

#[test]
#[cfg_attr(target_os = "macos", ignore = "APFS refuses names that aren't UTF-8")]
fn file_names_that_are_not_text() {
    let h = Home::new(0);
    let dir = h.path().join("mail/in");
    std::fs::create_dir_all(&dir).unwrap();
    let name = std::ffi::OsStr::from_bytes(b"\xff\xfe");
    std::fs::write(dir.join(name), "From: a@x\nMessage-ID: <a>\n\nx\n").unwrap();
    h.run(&["new"]);
    let out = h
        .command(&["search", "--output=files", "--format=text0", "*"])
        .output()
        .unwrap();
    assert!(out.stdout.ends_with(b"/mail/in/\xff\xfe\0"), "{out:?}");
}

#[test]
fn printed_ids_are_raw_and_find_their_message() {
    let h = Home::new(1);
    let ids = [
        "a)b@x",
        "a(b@x",
        "a\"b@x",
        "\"lead@x",
        "zz)OR(tag:inbox",
        "zz\u{c}or\u{c}tag:new",
    ];
    for (i, id) in ids.iter().enumerate() {
        let text = format!("From: a@x\nSubject: s\nMessage-ID: <{id}>\n\nhi\n");
        std::fs::write(h.path().join(format!("mail/f0/cur/odd{i}:2,S")), text).unwrap();
    }
    h.run(&["new"]);
    let mut want: Vec<String> = ids.iter().map(|id| format!("id:{id}")).collect();
    want.push("id:0@x".into());
    want.sort();
    for (format, end) in [("text", '\n'), ("text0", '\0')] {
        let out = h.run(&[
            "search",
            "--output=messages",
            &format!("--format={format}"),
            "*",
        ]);
        let mut got: Vec<&str> = out.split_terminator(end).collect();
        got.sort_unstable();
        assert_eq!(got, want);
    }
    for (i, term) in want.iter().enumerate() {
        assert_eq!(
            h.run(&["search", "--output=messages", term]),
            format!("{term}\n")
        );
        h.run(&["tag", &format!("+t{i}"), "--", term]);
        assert_eq!(h.count(&format!("tag:t{i}")), 1, "{term}");
        assert_eq!(
            feed(&h, &["tag", "--batch"], &format!("+b{i} -- {term}\n")).0,
            Some(0)
        );
        assert_eq!(h.count(&format!("tag:b{i}")), 1, "{term}");
    }
}

#[test]
fn batch_keeps_a_form_feed_that_ends_an_id() {
    let h = Home::new(0);
    let cur = h.path().join("mail/f0/cur");
    std::fs::create_dir_all(&cur).unwrap();
    for (name, id) in [("a", "v@x"), ("b", "v@x\u{c}")] {
        let text = format!("From: a@x\nSubject: {name}\nMessage-ID: <{id}>\n\nhi\n");
        std::fs::write(cur.join(format!("{name}:2,S")), text).unwrap();
    }
    h.run(&["new"]);
    assert_eq!(h.count("*"), 2);
    let input = "+t -- id:v@x\u{c}\n";
    assert_eq!(feed(&h, &["tag", "--batch"], input).0, Some(0));
    assert_eq!(
        h.run(&["search", "--output=messages", "tag:t"]),
        "id:v@x\u{c}\n"
    );
}

#[test]
fn ids_that_raw_text_would_misread_are_quoted() {
    let h = Home::new(1);
    let odd = [
        ("zz or tag:new", "id:\"zz or tag:new\""),
        ("<yy  or  tag:new>", "id:\"yy or tag:new\""),
        ("<\"0@x\">", "id:\"\"\"0@x\"\"\""),
    ];
    for (i, (field, _)) in odd.iter().enumerate() {
        let text = format!("From: a@x\nSubject: s\nMessage-ID: {field}\n\nhi\n");
        std::fs::write(h.path().join(format!("mail/f0/cur/odd{i}:2,S")), text).unwrap();
    }
    h.run(&["new"]);
    let mut want: Vec<&str> = odd.iter().map(|(_, term)| *term).collect();
    want.push("id:0@x");
    want.sort_unstable();
    for (format, end) in [("text", '\n'), ("text0", '\0')] {
        let out = h.run(&[
            "search",
            "--output=messages",
            &format!("--format={format}"),
            "*",
        ]);
        let mut got: Vec<&str> = out.split_terminator(end).collect();
        got.sort_unstable();
        assert_eq!(got, want);
    }
    for (i, term) in want.iter().enumerate() {
        h.run(&["tag", &format!("+t{i}"), "--", term]);
        assert_eq!(
            feed(&h, &["tag", "--batch"], &format!("+b{i} -- {term}\n")).0,
            Some(0)
        );
        for tag in ["t", "b"] {
            let found = h.run(&["search", "--output=messages", &format!("tag:{tag}{i}")]);
            assert_eq!(found, format!("{term}\n"));
        }
    }
}

/// Two users of one group can share an index: whoever creates its files, the
/// group can write them if it can write the directory.
#[test]
fn a_shared_index_directory_gives_the_group_its_files() {
    use std::os::unix::fs::PermissionsExt;
    for (dir_mode, want) in [
        (0o2770, 0o660),
        (0o2750, 0o600),
        // Another member's files, such as SQLite's -wal, could belong to a
        // different group.
        (0o770, 0o600),
        (0o755, 0o600),
        (0o700, 0o600),
    ] {
        let h = Home::new(1);
        let dir = h.path().join("mail/.notmuch");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
        h.run(&["new"]);
        h.run(&["tag", "+a", "*"]);
        for f in std::fs::read_dir(&dir).unwrap() {
            let f = f.unwrap();
            let mode = f.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, want, "{:?} in {dir_mode:o}", f.file_name());
        }
    }
}

/// Without the setgid bit new files belong to the creator's own group, which
/// may hold other people than the group of the directory.
#[test]
#[cfg_attr(target_os = "macos", ignore = "no /proc")]
fn only_the_group_of_the_directory_gets_the_index() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, chown};
    let h = Home::new(1);
    let dir = h.path().join("mail/.notmuch");
    std::fs::create_dir(&dir).unwrap();
    let own = dir.metadata().unwrap().gid();
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let groups = status.lines().find_map(|l| l.strip_prefix("Groups:"));
    let other = groups
        .unwrap()
        .split_whitespace()
        .map(|g| g.parse::<u32>().unwrap())
        .find(|g| *g != own);
    let Some(other) = other else {
        eprintln!("skipped: this user is in one group only");
        return;
    };
    chown(&dir, None, Some(other)).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o770)).unwrap();
    h.run(&["new"]);
    for f in std::fs::read_dir(&dir).unwrap() {
        let f = f.unwrap();
        let mode = f.metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{:?}", f.file_name());
    }
}

/// notmuch says nothing and exits 0 when it cannot save a tag change.
#[test]
fn a_tag_change_that_cannot_be_saved_fails() {
    use std::os::unix::fs::PermissionsExt;
    let h = Home::new(2);
    h.run(&["new"]);
    let dir = h.path().join("mail/.notmuch");
    let modes = |dir_mode, file_mode| {
        for f in std::fs::read_dir(&dir).unwrap() {
            let p = f.unwrap().path();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(file_mode)).unwrap();
        }
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(dir_mode)).unwrap();
    };
    for (dir_mode, file_mode) in [(0o500, 0o600), (0o500, 0o400), (0o700, 0o400)] {
        modes(dir_mode, file_mode);
        let out = h.command(&["tag", "+x", "*"]).output().unwrap();
        modes(0o700, 0o600);
        // Either it was saved, or it says that it was not.
        let saved = h.count("tag:x") == 2;
        assert_eq!(out.status.success(), saved, "{dir_mode:o} {file_mode:o}");
        assert_eq!(out.stderr.is_empty(), saved);
        h.run(&["tag", "-x", "*"]);
        h.check();
    }
}

#[test]
fn a_dump_does_not_write_through_a_link() {
    let h = Home::new(1);
    h.run(&["new"]);
    let (victim, link) = (h.path().join("victim"), h.path().join("out"));
    std::fs::write(&victim, "precious").unwrap();
    std::os::unix::fs::symlink(&victim, &link).unwrap();
    h.run(&["dump", "--output=out"]);
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
    assert!(link.symlink_metadata().unwrap().is_file());
}

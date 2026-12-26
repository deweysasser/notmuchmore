//! Killing the program at any moment must lose nothing but time (TXN-5).

mod common;
use common::Home;
use std::time::{Duration, Instant};

#[test]
fn killed_while_indexing() {
    const N: usize = 1500;
    let whole = Home::new(N);
    let start = Instant::now();
    whole.run(&["new", "--quiet"]);
    let full = start.elapsed();
    let want = whole.run(&["dump"]);

    let h = Home::new(N);
    // Commit often, so that there is something to find between commits.
    h.run(&["config", "set", "database.autocommit", "100"]);
    let (mut killed, mut partial) = (0, 0);
    // The load of the machine may change, so go on until both have been seen.
    for i in 0..75 {
        if i >= 25 && partial > 0 && killed >= 5 {
            break;
        }
        let mut p = h.command(&["new", "--quiet"]).spawn().unwrap();
        std::thread::sleep(full.mul_f64(0.04 * f64::from(i % 12) + 0.01));
        killed += usize::from(p.try_wait().unwrap().is_none());
        p.kill().unwrap();
        p.wait().unwrap();
        let out = h.command(&["count"]).output().unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        // The only acceptable failure is that there is nothing yet.
        assert!(out.status.success() || err.contains("no database"), "{err}");
        if out.status.success() {
            let n = h.count("*");
            partial += usize::from(n > 0 && n < N);
            h.check();
            if n == N {
                // Nothing left to interrupt, so start again.
                std::fs::remove_dir_all(h.path().join("mail/.notmuch")).unwrap();
            }
        }
    }
    assert!(partial > 0, "no run was killed between commits");
    assert!(killed >= 5, "only {killed} runs were killed in time");
    println!("{killed} killed, {partial} left a partial index");
    h.run(&["new", "--quiet"]);
    h.check();
    assert_eq!(h.run(&["dump"]), want);
    let threads = |h: &Home| h.run(&["count", "--output=threads", "*"]);
    assert_eq!(threads(&h), threads(&whole));
}

/// Every message is flagged exactly if its file says so.
fn flags_agree(h: &Home) -> bool {
    let files = h.run(&["search", "--output=files", "*"]);
    let flagged = files.lines().filter(|f| f.ends_with(":2,FS")).count();
    files.lines().all(|f| std::path::Path::new(f).exists()) && h.count("tag:flagged") == flagged
}

#[test]
fn killed_while_tagging() {
    const N: usize = 1500;
    let h = Home::new(N);
    h.run(&["new", "--quiet"]);
    // Changes files as well as tags, in one transaction.
    let (on, off) = (
        ["tag", "+flagged", "-new", "*"],
        ["tag", "-flagged", "+new", "*"],
    );
    let start = Instant::now();
    h.run(&on);
    let full = start.elapsed();
    h.run(&off);
    let (mut none, mut all, mut torn) = (0, 0, 0);
    for i in 0..60 {
        if i >= 20 && none > 0 && all > 0 && torn > 0 {
            break;
        }
        let mut p = h.command(&on).spawn().unwrap();
        std::thread::sleep(full.mul_f64(0.07 * f64::from(i % 25)));
        let _ = p.kill();
        p.wait().unwrap();
        // Each message has all of the change or none of it.
        let done = h.count("tag:flagged");
        assert_eq!(done + h.count("tag:new"), N);
        assert_eq!(h.count("tag:flagged and tag:new"), 0);
        none += usize::from(done == 0);
        all += usize::from(done == N);
        // Files may be ahead of the index, and `new` puts that right (MDS-10).
        torn += usize::from(!flags_agree(&h));
        h.run(&["new", "--quiet"]);
        assert_eq!(h.count("*"), N);
        assert!(flags_agree(&h));
        h.run(&["tag", "-flagged", "+new", "*"]);
    }
    println!("{none} not done, {all} done, {torn} with files ahead of the index");
    assert!(none > 0 && all > 0 && torn > 0, "{none} {all} {torn}");
    h.check();
}

#[test]
fn killed_while_moving_and_removing() {
    const N: usize = 1500;
    let h = Home::new(N);
    h.run(&["config", "set", "database.autocommit", "50"]);
    h.run(&["new", "--quiet"]);
    h.run(&["tag", "+precious", "*"]);
    let mail = h.path().join("mail");
    let (mut from, mut time) = (1, Duration::from_millis(400));
    let mut partial = 0;
    for i in 0..36 {
        if i >= 12 && partial > 0 {
            break;
        }
        // One folder goes away and comes back; the others are renamed.
        let name = |n: usize, k: usize| {
            mail.join(if n == 0 {
                format!("f{k}")
            } else {
                format!("g{n}-{k}")
            })
        };
        for k in 1..5 {
            std::fs::rename(name(from - 1, k), name(from, k)).unwrap();
        }
        from += 1;
        let mut p = h.command(&["new", "--quiet"]).spawn().unwrap();
        std::thread::sleep(time.mul_f64(0.08 * f64::from(i % 12)));
        let _ = p.kill();
        p.wait().unwrap();
        partial += usize::from(h.run(&["search", "--output=files", "*"]).lines().count() != N);
        assert_eq!(h.count("tag:precious"), N, "tags lost in round {i}");
        let start = Instant::now();
        h.run(&["new", "--quiet"]);
        time = time.max(start.elapsed());
        assert_eq!((h.count("tag:precious"), h.count("*")), (N, N));
        h.check();
    }
    assert!(partial > 0, "never killed halfway");
}

#[test]
fn interrupt_stops_cleanly() {
    let h = Home::new(3000);
    h.run(&["config", "set", "database.autocommit", "50"]);
    let mut p = h.command(&["new"]).spawn().unwrap();
    // Once something is stored, it is certainly past its preparations.
    while h.command(&["count"]).output().unwrap().stdout.trim_ascii() <= b"0".as_slice() {
        assert!(
            p.try_wait().unwrap().is_none(),
            "ended before it stored anything"
        );
    }
    let pid = p.id().to_string();
    assert!(
        std::process::Command::new("kill")
            .args(["-INT", &pid])
            .status()
            .unwrap()
            .success()
    );
    let out = p.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("Interrupted"), "{err}");
    assert!((1..3000).contains(&h.count("*")));
    h.check();
    h.run(&["new"]);
    assert_eq!(h.count("*"), 3000);
}

#[test]
fn killed_while_creating_the_index() {
    let h = Home::new(20);
    for i in 0..40 {
        let mut p = h.command(&["new", "--quiet"]).spawn().unwrap();
        std::thread::sleep(Duration::from_micros(i * 500));
        let _ = p.kill();
        p.wait().unwrap();
        h.run(&["new", "--quiet"]);
        assert_eq!(h.count("*"), 20);
        std::fs::remove_dir_all(h.path().join("mail/.notmuch")).unwrap();
    }
}

#[test]
fn killed_while_reindexing_or_compacting() {
    const N: usize = 1000;
    let h = Home::new(N);
    h.run(&["new", "--quiet"]);
    h.run(&["tag", "+precious", "*"]);
    let want = h.run(&["dump"]);
    for args in [&["reindex", "*"][..], &["compact", "--quiet"]] {
        let start = Instant::now();
        h.run(args);
        let full = start.elapsed();
        let mut killed = 0;
        for i in 0..8 {
            let mut p = h.command(args).spawn().unwrap();
            std::thread::sleep(full.mul_f64(0.12 * f64::from(i)));
            killed += usize::from(p.try_wait().unwrap().is_none());
            let _ = p.kill();
            p.wait().unwrap();
            h.check();
            assert_eq!(h.run(&["dump"]), want, "{args:?}, round {i}");
        }
        assert!(killed > 0, "{args:?} always finished");
    }
}

/// A delivery that reported success is there. One that was killed left either
/// nothing or a whole message.
#[test]
fn killed_while_inserting() {
    use std::io::Write;
    let h = Home::new(1);
    let folder = h.path().join("mail/in");
    for d in ["cur", "new", "tmp"] {
        std::fs::create_dir_all(folder.join(d)).unwrap();
    }
    h.run(&["new", "--quiet"]);
    let end = "common end\n";
    let deliver = |id: String| {
        let args = ["insert", "--folder=in", "+mine"];
        let mut c = h.command(&args);
        let mut p = c.stdin(std::process::Stdio::piped()).spawn().unwrap();
        let text = format!(
            "From: a@x\nMessage-ID: <{id}@k>\n\n{}{end}",
            "text ".repeat(9999)
        );
        p.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        p
    };
    let start = Instant::now();
    assert!(deliver("first".into()).wait().unwrap().success());
    let full = start.elapsed();
    let mut done = vec!["first".to_owned()];
    for i in 0..60 {
        let id = format!("k{i}");
        let mut p = deliver(id.clone());
        std::thread::sleep(full.mul_f64(0.06 * f64::from(i % 20)));
        let _ = p.kill();
        if p.wait().unwrap().success() {
            done.push(id);
        }
    }
    h.run(&["new", "--quiet"]);
    for id in &done {
        assert_eq!(h.count(&format!("id:{id}@k and tag:mine")), 1, "{id}");
    }
    for file in std::fs::read_dir(folder.join("new")).unwrap() {
        let text = std::fs::read_to_string(file.unwrap().path()).unwrap();
        assert!(text.ends_with(end));
    }
    assert!(done.len() < 61, "none was killed in time");
    h.check();
}

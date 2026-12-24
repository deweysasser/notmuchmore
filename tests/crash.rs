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
    for i in 0..25 {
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
    for i in 0..20 {
        let mut p = h.command(&on).spawn().unwrap();
        std::thread::sleep(full.mul_f64(0.07 * f64::from(i)));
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
    for i in 0..12 {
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
        std::thread::sleep(time.mul_f64(0.08 * f64::from(i)));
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
    let p = h.command(&["new"]).spawn().unwrap();
    std::thread::sleep(Duration::from_millis(60));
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
    // It may have finished, or not yet have installed its handler.
    if out.status.code() == Some(1) {
        assert!(err.contains("Interrupted"), "{err}");
        h.check();
    }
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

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

#[test]
fn killed_while_tagging() {
    let h = Home::new(1500);
    h.run(&["new", "--quiet"]);
    for i in 0..12u32 {
        let tag = format!("+t{i}");
        let mut p = h.command(&["tag", &tag, "-new", "*"]).spawn().unwrap();
        std::thread::sleep(Duration::from_millis(u64::from(i) * 4));
        let _ = p.kill();
        p.wait().unwrap();
        // Each message has all of the change or none of it.
        let added = h.count(&format!("tag:t{i}"));
        assert_eq!(h.count(&format!("tag:t{i} and tag:new")), 0);
        assert!(added <= 1500);
        h.run(&["tag", "+new", "*"]);
    }
    h.check();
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

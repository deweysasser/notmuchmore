//! Several programs on one index at the same time (TXN-8 to TXN-14).

mod common;
use common::Home;
use std::time::{Duration, Instant};

#[test]
fn tagging_and_searching_while_indexing() {
    let h = Home::new(200);
    h.run(&["new", "--quiet"]);
    h.add(200..6000);
    let mut indexing = h.command(&["new", "--quiet"]).spawn().unwrap();
    let (mut n, mut times) = (0, Vec::new());
    while indexing.try_wait().unwrap().is_none() {
        let start = Instant::now();
        // Also renames the file, while `new` may be about to read it.
        let flag = if n / 200 % 2 == 0 {
            "+flagged"
        } else {
            "-flagged"
        };
        h.run(&["tag", &format!("+c{n}"), flag, &format!("id:{}@x", n % 200)]);
        times.push(start.elapsed());
        assert!(h.count("*") >= 200);
        n += 1;
    }
    assert!(indexing.wait().unwrap().success());
    times.sort();
    let (most, worst) = (times[n * 95 / 100], times[n - 1]);
    println!("{n} tag changes while indexing, 95% within {most:?}, slowest {worst:?}");
    assert!(n >= 3, "indexing ended too soon to test anything");
    // The target is 250 ms (TXN-8); this leaves room for a debug build on a
    // busy machine, but not for `new` keeping the lock to itself.
    assert!(
        most < Duration::from_secs(1) && worst < Duration::from_secs(5),
        "tag changes waited {most:?}, one {worst:?}"
    );
    assert_eq!(h.count("*"), 6000);
    for i in 0..n {
        assert_eq!(
            h.count(&format!("tag:c{i} and id:{}@x", i % 200)),
            1,
            "change {i} was lost"
        );
    }
    h.check();
}

#[test]
fn many_writers_lose_nothing() {
    let h = Home::new(50);
    h.run(&["new", "--quiet"]);
    std::thread::scope(|s| {
        for w in 0..8 {
            let h = &h;
            s.spawn(move || {
                for i in 0..10 {
                    h.run(&["tag", &format!("+w{w}n{i}"), "id:7@x"]);
                }
            });
        }
    });
    let tags = h.run(&["search", "--output=tags", "id:7@x"]);
    assert_eq!(tags.lines().filter(|t| t.starts_with('w')).count(), 80);
    h.check();
}

#[test]
fn two_indexers_and_a_removal() {
    let h = Home::new(1500);
    let a = h.command(&["new", "--quiet"]).spawn().unwrap();
    let b = h.command(&["new", "--quiet"]).spawn().unwrap();
    for p in [a, b] {
        let out = p.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(h.count("*"), 1500);
    h.check();
    std::fs::remove_dir_all(h.path().join("mail/f1")).unwrap();
    let tag = h.command(&["tag", "+gone", "*"]).spawn().unwrap();
    h.run(&["new", "--quiet"]);
    assert!(tag.wait_with_output().unwrap().status.success());
    assert_eq!(h.count("*"), 1200);
    h.check();
}

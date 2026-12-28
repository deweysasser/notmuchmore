//! Metrics options and environment variables, through the built binary.

mod common;
use common::Home;
use std::io::Write;
use std::net::UdpSocket;
use std::time::Duration;

fn statsd_server() -> (UdpSocket, String) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let addr = socket.local_addr().unwrap().to_string();
    (socket, addr)
}

/// Reads packets until one has a line starting with `last`; returns every line.
fn lines_until(socket: &UdpSocket, last: &str) -> Vec<String> {
    let mut got: Vec<String> = Vec::new();
    let mut buf = vec![0u8; 65536];
    while !got.iter().any(|l| l.starts_with(last)) {
        let n = socket.recv(&mut buf).expect("statsd packet");
        got.extend(String::from_utf8_lossy(&buf[..n]).lines().map(String::from));
    }
    got
}

/// Runs a command; returns its exit code, stdout and stderr.
fn run(h: &Home, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let out = h.command(args).envs(env.iter().copied()).output().unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn statsd_option() {
    let h = Home::new(3);
    let (socket, addr) = statsd_server();
    let (code, _, err) = run(&h, &[&format!("--statsd={addr}"), "new"], &[]);
    assert_eq!(code, Some(0), "{err}");
    // The prefix defaults to the program name; the program flushes before exiting.
    let lines = lines_until(&socket, "notmuchmore.command.duration:");
    for want in [
        "notmuchmore.new.files:3|c|#change:processed",
        "notmuchmore.new.files:3|c|#change:added",
        "notmuchmore.new.files:0|c|#change:removed",
    ] {
        assert!(lines.iter().any(|l| l == want), "{want} not in {lines:?}");
    }
    let duration = lines.last().unwrap();
    assert!(
        duration.ends_with("|h|#command:new,status:ok"),
        "{duration}"
    );
}

#[test]
fn statsd_environment() {
    let h = Home::new(1);
    h.run(&["new"]);
    let (socket, addr) = statsd_server();
    let (code, out, err) = run(
        &h,
        &["count", "*"],
        &[("STATSD_ADDR", &addr), ("STATS_PREFIX", "svc")],
    );
    assert_eq!((code, out.as_str()), (Some(0), "1\n"), "{err}");
    let lines = lines_until(&socket, "svc.command.duration:");
    assert!(
        lines[0].ends_with("|h|#command:count,status:ok"),
        "{lines:?}"
    );
}

#[test]
fn failing_command_is_counted() {
    let h = Home::new(1);
    h.run(&["new"]);
    let (socket, addr) = statsd_server();
    let (code, _, _) = run(
        &h,
        &[&format!("--statsd={addr}"), "--uuid=nope", "count", "*"],
        &[],
    );
    assert_eq!(code, Some(1));
    let lines = lines_until(&socket, "notmuchmore.command.duration:");
    assert!(
        lines[0].ends_with("|h|#command:count,status:error"),
        "{lines:?}"
    );
}

#[test]
fn start_failure_exits_1_before_the_command() {
    let h = Home::new(1);
    let (code, out, err) = run(&h, &["--otlp-metrics=localhost:4318", "new"], &[]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(err.contains("starting metrics"), "{err}");
    assert!(err.contains("not an http(s) URL"), "{err}");
    assert!(!h.index().exists(), "the command did not run");
}

#[test]
fn insert_asks_to_try_later_when_metrics_fail() {
    let h = Home::new(1);
    h.run(&["new"]);
    let mut p = h
        .command(&["insert"])
        .env("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", "://bad")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    p.stdin
        .take()
        .unwrap()
        .write_all(b"From: a@x\nMessage-ID: <new@x>\n\nhi\n")
        .unwrap();
    let out = p.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(75), "EX_TEMPFAIL: the MTA retries");
    assert_eq!(h.count("id:new@x"), 0, "nothing delivered");
}

#[test]
fn options_beat_the_environment() {
    let h = Home::new(1);
    h.run(&["new"]);
    let (socket, addr) = statsd_server();
    let (env_socket, env_addr) = statsd_server();
    env_socket
        .set_read_timeout(Some(Duration::from_millis(300)))
        .unwrap();
    let (code, _, err) = run(
        &h,
        &[
            &format!("--statsd={addr}"),
            "--stats-prefix=opt",
            "count",
            "*",
        ],
        &[("STATSD_ADDR", &env_addr), ("STATS_PREFIX", "env")],
    );
    assert_eq!(code, Some(0), "{err}");
    lines_until(&socket, "opt.command.duration:");
    assert!(
        env_socket.recv(&mut [0; 1024]).is_err(),
        "nothing to the env's address"
    );

    // An option can also switch off what the environment switched on.
    let (code, _, err) = run(
        &h,
        &["--statsd=false", "count", "*"],
        &[("STATSD_ADDR", &env_addr)],
    );
    assert_eq!(code, Some(0), "{err}");
    assert!(env_socket.recv(&mut [0; 1024]).is_err(), "switched off");
}

#[test]
fn bare_switch_does_not_take_the_command() {
    let h = Home::new(1);
    // Bare --statsd sends to localhost:8125, where nothing may listen: UDP sends
    // never fail.
    let (code, _, err) = run(&h, &["--statsd", "new"], &[]);
    assert_eq!(code, Some(0), "{err}");
    let (code, out, err) = run(&h, &["--statsd", "count", "*"], &[]);
    assert_eq!((code, out.as_str()), (Some(0), "1\n"), "{err}");
}

#[test]
fn switched_off_by_environment() {
    let h = Home::new(1);
    let (code, _, err) = run(
        &h,
        &["new"],
        &[
            ("STATSD_ADDR", "off"),
            ("OTEL_EXPORTER_OTLP_METRICS_ENDPOINT", ""),
            ("STATS_PREFIX", "unused"),
        ],
    );
    assert_eq!(code, Some(0), "{err}");
}

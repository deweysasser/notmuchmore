//! Metrics flags and environment variables, through the built binary.

use std::net::{TcpListener, UdpSocket};
use std::process::Command;
use std::time::Duration;

use assert_cmd::assert::OutputAssertExt;
use predicates::prelude::*;

fn bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-program"));
    for var in [
        "LOG_LEVEL",
        "LOG_FORMAT",
        "LOG_TARGET",
        "RUST_LOG",
        "STATSD_ADDR",
        "PROMETHEUS_LISTEN",
        "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
        "STATS_PREFIX",
    ] {
        cmd.env_remove(var);
    }
    cmd
}

fn statsd_server() -> (UdpSocket, String) {
    let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let addr = socket.local_addr().unwrap().to_string();
    (socket, addr)
}

fn next(socket: &UdpSocket) -> String {
    let mut buf = vec![0u8; 65536];
    let n = socket.recv(&mut buf).expect("statsd packet");
    String::from_utf8_lossy(&buf[..n]).into_owned()
}

#[test]
fn statsd_flag() {
    let (socket, addr) = statsd_server();
    bin()
        .args(["--statsd", &addr, "hello"])
        .assert()
        .success()
        .stdout("Hello, world!\n");
    // The prefix defaults to the program name; the program flushes before exiting.
    assert_eq!(next(&socket), "rust-program.greetings:1|c");
}

#[test]
fn statsd_environment() {
    let (socket, addr) = statsd_server();
    bin()
        .env("STATSD_ADDR", &addr)
        .env("STATS_PREFIX", "svc")
        .assert()
        .success();
    assert_eq!(next(&socket), "svc.greetings:1|c");
}

#[test]
fn start_failure_exits_1_before_the_command() {
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    bin()
        .args([
            "--log-format",
            "json",
            "--prometheus",
            &busy.local_addr().unwrap().to_string(),
        ])
        .assert()
        .code(1)
        .stdout("")
        .stderr(predicate::str::contains("Starting metrics failed"));

    bin()
        .args(["--otlp-metrics", "localhost:4318"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not an http(s) URL"));
}

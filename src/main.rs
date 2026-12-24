//! Command line. Everything of substance is in the library.
#![forbid(unsafe_code)]

mod cli;

use std::process::ExitCode;

fn main() -> ExitCode {
    // Rust ignores SIGPIPE, so `notmuchmore search | head` reports an error
    // on write instead; `cli::run` treats that as a normal end.
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match cli::run(&args) {
        Ok(code) => ExitCode::from(code),
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

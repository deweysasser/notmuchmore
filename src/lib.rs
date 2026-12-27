//! Everything except process setup lives in the library, so tests can run the whole
//! program in-process with captured output. `main.rs` only installs the logger,
//! starts the Tokio runtime and handles signals.

pub mod cli;
pub mod commands;
pub mod io;
pub mod logging;
pub mod signals;

use std::ffi::OsString;
use std::io::Write;

use clap::Parser;
use tokio_util::sync::CancellationToken;
use tracing::Dispatch;

use crate::cli::Cli;
use crate::commands::Context;
use crate::io::Io;

/// The command succeeded.
pub const EXIT_OK: u8 = 0;
/// The command failed.
pub const EXIT_ERROR: u8 = 1;
/// The command line was invalid. `main` reports 128+N when stopped by signal N.
pub const EXIT_USAGE: u8 = 2;

/// Program version, from git at build time (see `build.rs`).
pub const VERSION: &str = env!("APP_VERSION");

/// A parsed command line, ready to run.
pub struct App {
    cli: Cli,
    io: Io,
    dispatch: Dispatch,
}

impl App {
    /// Parses `args` (including the program name) and builds the logger.
    ///
    /// # Errors
    ///
    /// Returns the exit code to use when the program should stop now: after printing
    /// help or the version (0), or after reporting an invalid command line on stderr (2).
    pub fn new<I, T>(args: I, io: Io) -> Result<Self, u8>
    where
        I: IntoIterator<Item = T>,
        T: Into<OsString> + Clone,
    {
        let cli = Cli::try_parse_from(args).map_err(|e| report_clap_error(&e, &io))?;
        let dispatch = cli.logging.dispatch(io.stderr.clone()).map_err(|message| {
            let mut stderr = io.stderr.clone();
            let _ = writeln!(
                stderr,
                "error: {message}\n\nFor more information, try '--help'."
            );
            EXIT_USAGE
        })?;
        Ok(Self { cli, io, dispatch })
    }

    /// The logger configured by the command line. `main` installs it process-wide;
    /// tests install it for one thread with `tracing::dispatcher::with_default`.
    #[must_use]
    pub fn dispatch(&self) -> &Dispatch {
        &self.dispatch
    }

    /// Runs the selected command and returns the exit code.
    ///
    /// Cancelling `cancel` (main does so on SIGINT/SIGTERM) asks the command to stop.
    pub async fn run(self, cancel: CancellationToken) -> u8 {
        let command = self.cli.command();
        tracing::debug!(version = VERSION, command = command.name(), "Starting");

        let ctx = Context {
            stdout: self.io.stdout.clone(),
            cancel,
        };
        match command.run(&ctx).await {
            Ok(()) => EXIT_OK,
            Err(e) => {
                tracing::error!(error = format!("{e:#}"), "Program failed");
                EXIT_ERROR
            }
        }
    }
}

/// Writes help and version to stdout and usage errors to stderr, returning clap's
/// exit code: 0 for help and version, 2 for errors.
fn report_clap_error(e: &clap::Error, io: &Io) -> u8 {
    let mut out = if e.use_stderr() {
        io.stderr.clone()
    } else {
        io.stdout.clone()
    };
    let rendered = e.render();
    let _ = if out.is_terminal() {
        write!(out, "{}", rendered.ansi())
    } else {
        write!(out, "{rendered}")
    };
    u8::try_from(e.exit_code()).unwrap_or(EXIT_USAGE)
}

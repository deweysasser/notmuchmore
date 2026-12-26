//! The library's error type.

use std::fmt;
use std::path::{Path, PathBuf};

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    /// A complete message for the user.
    Msg(String),
    Io(PathBuf, std::io::Error),
    Sql(rusqlite::Error),
}

const OUTPUT: &str = "standard output";

impl Error {
    /// Whether the result could not be written.
    pub fn is_output(&self) -> bool {
        matches!(self, Error::Io(p, _) if p.as_os_str() == OUTPUT)
    }

    pub fn msg(text: impl Into<String>) -> Self {
        Error::Msg(text.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            // Names and IDs in it come from mail.
            Error::Msg(m) => f.write_str(&harmless(m)),
            Error::Io(path, e) => write!(f, "{}: {e}", harmless(&path.display().to_string())),
            Error::Sql(e) => write!(f, "database error: {e}"),
        }
    }
}

/// Takes out what could control a terminal, but keeps the lines.
pub fn harmless(text: &str) -> String {
    text.replace(|c: char| c.is_control() && c != '\n', "?")
}

impl std::error::Error for Error {}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        Error::Sql(e)
    }
}

/// An error from writing a result, which goes to standard output.
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(OUTPUT.into(), e)
    }
}

/// Adds the path to an I/O error.
pub trait IoContext<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn at(self, path: impl AsRef<Path>) -> Result<T> {
        self.map_err(|e| Error::Io(path.as_ref().to_owned(), e))
    }
}

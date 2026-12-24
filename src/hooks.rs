//! User scripts run around commands (§10). Never call these while writing:
//! hooks may write to the database themselves (HOK-3).

use crate::error::{Error, Result};
use std::path::Path;
use std::process::Command;

/// Runs a hook. A missing one is fine.
pub fn run(dir: &Path, name: &str, config: Option<&Path>) -> Result<()> {
    // A relative path could run whatever is in the current directory or $PATH.
    if !dir.is_absolute() {
        return Err(Error::msg(format!(
            "Error: hook directory '{}' is not an absolute path.",
            dir.display()
        )));
    }
    let path = dir.join(name);
    if !path.exists() {
        return Ok(());
    }
    let mut cmd = Command::new(&path);
    if let Some(c) = config {
        cmd.env("NOTMUCH_CONFIG", c);
    }
    match cmd.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(Error::msg(format!("Error: {name} hook failed: {s}"))),
        Err(e) => Err(Error::msg(format!(
            "Error: {name} hook {}: {e}",
            path.display()
        ))),
    }
}

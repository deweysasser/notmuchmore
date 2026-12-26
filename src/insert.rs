//! Delivers one message into a maildir and the index (§11.9).

use crate::config::Config;
use crate::error::{Error, IoContext, Result};
use crate::maildir;
use crate::message::IndexConfig;
use crate::new::{self, Parsed};
use crate::store::{Added, FilePath, Store, tags_of};
use crate::tagop::{self, TagOp};
use crate::text::Tokenizer;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Default)]
pub struct InsertOptions {
    /// Relative to the mail root.
    pub folder: Vec<u8>,
    pub create_folder: bool,
    /// Keep the file even if it cannot be indexed (INS-8).
    pub keep: bool,
    pub world_readable: bool,
    pub ops: Vec<TagOp>,
}

/// A file that goes away again unless its delivery succeeds.
struct Delivery {
    path: PathBuf,
    done: bool,
}

impl Delivery {
    /// Moves the file, and makes sure that it stays there.
    fn place(&mut self, to: PathBuf) -> Result<()> {
        maildir::rename_new(&self.path, &to).at(&to)?;
        self.path = to;
        sync_dir(self.path.parent().unwrap_or(Path::new("/")))
    }
}

impl Drop for Delivery {
    fn drop(&mut self) {
        if !self.done {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    File::open(dir).and_then(|d| d.sync_all()).at(dir)
}

/// The folder as directory records spell it: no empty parts and no dots, or
/// `new` would take the file for another one.
fn clean(folder: &[u8]) -> Result<Vec<u8>> {
    let parts: Vec<&[u8]> = folder
        .split(|&b| b == b'/')
        .filter(|p| !p.is_empty() && *p != b".")
        .collect();
    if parts.iter().any(|p| *p == b"..") {
        return Err(Error::msg(format!(
            "Error: invalid folder name: '{}'",
            String::from_utf8_lossy(folder)
        )));
    }
    Ok(parts.join(&b'/'))
}

fn unique_name() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let uname = rustix::system::uname();
    // `/` and `:` would change what the name means.
    let host = uname.nodename().to_string_lossy().replace(['/', ':'], "_");
    format!(
        "{}.M{}P{}.{host}",
        now.as_secs(),
        now.subsec_micros(),
        std::process::id()
    )
}

/// Makes the folder's `cur`, `new` and `tmp`, and makes sure that they stay.
fn create(root: &Path, folder: &Path, mode: u32) -> Result<()> {
    for sub in ["cur", "new", "tmp"] {
        let dir = folder.join(sub);
        DirBuilder::new()
            .recursive(true)
            .mode(mode)
            .create(&dir)
            .at(&dir)?;
    }
    folder
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .try_for_each(sync_dir)
}

/// Delivers `mail`. On success it is safely on disk (INS-9).
pub fn run(store: &mut Store, config: &Config, mail: &[u8], options: &InsertOptions) -> Result<()> {
    let root = config.paths()?.mail_root;
    let index = config.index_config()?;
    let sync = config.boolean("maildir.synchronize_flags")?;
    let folder = clean(&options.folder)?;
    let in_folder = |sub: &str, name: &str| FilePath {
        dir: match folder.as_slice() {
            b"" => sub.into(),
            f => [f, b"/", sub.as_bytes()].concat(),
        },
        name: name.into(),
    };
    if mail.is_empty() {
        return Err(Error::msg("Error: there is no message on standard input."));
    }

    let (file_mode, dir_mode) = match options.world_readable {
        true => (0o644, 0o755),
        false => (0o600, 0o700),
    };
    let dir = in_folder("", "").under(&root);
    if options.create_folder {
        create(&root, &dir, dir_mode)?;
    }
    for sub in ["cur", "new", "tmp"] {
        if !dir.join(sub).is_dir() {
            return Err(Error::msg(format!(
                "Error: {} is not a maildir folder. Use --create-folder to make it one.",
                dir.display()
            )));
        }
    }

    let name = unique_name();
    let tmp = in_folder("tmp", &name).under(&root);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(file_mode)
        .open(&tmp)
        .at(&tmp)?;
    let mut delivery = Delivery {
        path: tmp.clone(),
        done: false,
    };
    let mut write = || -> std::io::Result<()> {
        match mail.strip_prefix(b"From ") {
            Some(rest) => {
                file.write_all(b"X-Envelope-From: ")?;
                file.write_all(rest)?;
            }
            None => file.write_all(mail)?,
        }
        file.sync_all()
    };
    write().at(&tmp)?;

    let target = in_folder("new", &name);
    let indexed = add(
        store,
        config,
        &index,
        &root,
        &target,
        sync,
        options,
        &mut delivery,
    );
    if let Err(e) = indexed {
        if !options.keep {
            return Err(e);
        }
        if delivery.path == tmp {
            delivery.place(target.under(&root))?;
        }
        eprintln!("Warning: the message was kept, but not indexed: {e}");
    }
    delivery.done = true;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn add(
    store: &mut Store,
    config: &Config,
    index: &IndexConfig,
    root: &Path,
    target: &FilePath,
    sync: bool,
    options: &InsertOptions,
    delivery: &mut Delivery,
) -> Result<()> {
    let mut tok = Tokenizer::new();
    let doc = match new::read(&delivery.path, index, &mut tok) {
        Parsed::Doc(doc) => doc,
        Parsed::NotMail => return Err(Error::msg("Error: this is not a mail message.")),
        Parsed::Vanished => return Err(Error::msg("Error: the new file disappeared.")),
        Parsed::Failed(why) => return Err(Error::msg(format!("Error: {why}"))),
    };
    store.write(|tx| {
        // The file moves under the lock, so that `new` cannot add it first.
        let (msg, fresh) = match tx.add_file(target, &doc)? {
            Added::New(msg) => (msg, true),
            Added::Duplicate(msg) => (msg, false),
            Added::Known => return Err(Error::msg("Error: the file name is already in use.")),
        };
        let mut tags = tags_of(tx, msg)?;
        if fresh {
            tags = config.new_tags();
            new::add_content_tags(&doc, &mut tags);
            tagop::apply(&options.ops, &mut tags);
            tx.set_tags(msg, &tags)?;
        }
        let place = maildir::wanted_path(target, &tags).filter(|_| sync);
        if let Some(place) = &place {
            tx.rename_file(target, place)?;
        }
        delivery.place(place.as_ref().unwrap_or(target).under(root))?;
        if tx.is_stale(msg)? {
            new::rebuild(tx, root, index, msg, &mut tok)?;
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        for (given, want) in [("", ""), ("a/b", "a/b"), ("/a//b/", "a/b"), ("./a/.", "a")] {
            assert_eq!(clean(given.as_bytes()).unwrap(), want.as_bytes(), "{given}");
        }
        for bad in ["..", "a/../b", "../a", "a/.."] {
            assert!(clean(bad.as_bytes()).is_err(), "{bad}");
        }
        assert!(clean(b"a..b").is_ok());
    }
}

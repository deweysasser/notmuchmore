//! Reads messages again and rebuilds what is derived from them (§5.6).

use crate::error::Result;
use crate::message::IndexConfig;
use crate::new::{self, Copies};
use crate::store::{MessageId, Store, tags_of};
use crate::text::Tokenizer;
use std::path::Path;
use std::time::{Duration, Instant};

/// Reindexes messages, and returns those left alone because no file of
/// theirs could be read. Gives way to other writers between messages.
pub fn run(
    store: &mut Store,
    root: &Path,
    index: &IndexConfig,
    ids: &[MessageId],
) -> Result<Vec<MessageId>> {
    let mut tok = Tokenizer::new();
    let mut skipped = Vec::new();
    let mut rest = ids.iter().copied().peekable();
    while rest.peek().is_some() {
        store.write(|tx| {
            let start = Instant::now();
            for msg in rest.by_ref() {
                if tx.has_files(msg)? {
                    match new::copies(tx, root, index, msg, &mut tok)? {
                        Copies::Read(docs) if !docs.is_empty() => {
                            tx.relink(msg, &docs)?;
                            tx.replace_text(msg, &docs)?;
                            tx.reset_index_properties(msg)?;
                            let mut tags = tags_of(tx, msg)?;
                            for doc in &docs {
                                new::add_content_tags(doc, &mut tags);
                            }
                            tx.set_tags(msg, &tags)?;
                        }
                        _ => skipped.push(msg),
                    }
                }
                let t = start.elapsed();
                if t > Duration::from_secs(1) || t > Duration::from_millis(20) && tx.wanted() {
                    break;
                }
            }
            Ok(())
        })?;
    }
    Ok(skipped)
}

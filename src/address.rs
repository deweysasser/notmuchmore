//! `address`: people in the headers of matching messages (§11.6).

use crate::emit::Value;
use crate::error::Result;
use crate::message::{self, Mailbox};
use crate::render::one_line;
use crate::search::{Search, Window};
use crate::store::files_of;
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dedup {
    No,
    /// Name and address must both be the same.
    Mailbox,
    /// The address decides, in any case. Shows the most common form.
    Address,
}

#[derive(Debug, Clone, Copy)]
#[allow(clippy::struct_excessive_bools)] // command-line flags
pub struct Options {
    pub sender: bool,
    pub recipients: bool,
    pub count: bool,
    /// Only the address, without the name.
    pub address_only: bool,
    pub dedup: Dedup,
}

/// One line of the result.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub who: Mailbox,
    pub count: usize,
}

impl Found {
    pub fn value(&self, o: &Options) -> Value {
        let mut out = vec![
            ("name".into(), self.who.name.as_str().into()),
            ("address".into(), self.who.address.as_str().into()),
            ("name-addr".into(), Value::Str(self.who.to_string())),
        ];
        if o.count {
            out.push(("count".into(), Value::Int(self.count as i64)));
        }
        Value::Map(out)
    }

    pub fn text(&self, o: &Options) -> String {
        let who = if o.address_only {
            self.who.address.clone()
        } else {
            self.who.to_string()
        };
        let who = one_line(&who);
        if o.count {
            format!("{}\t{who}", self.count)
        } else {
            who
        }
    }
}

/// Counts people, in the order in which they first appear.
#[derive(Default)]
struct Tally {
    places: HashMap<Mailbox, usize>,
    found: Vec<Found>,
}

impl Tally {
    /// Returns whether this one is new.
    fn add(&mut self, who: Mailbox) -> bool {
        let next = self.found.len();
        let at = *self.places.entry(who.clone()).or_insert(next);
        if at == next {
            self.found.push(Found { who, count: 1 });
        } else {
            self.found[at].count += 1;
        }
        at == next
    }

    /// Joins those with the same address.
    fn by_address(self) -> Vec<Found> {
        let mut places: HashMap<String, usize> = HashMap::new();
        let mut out: Vec<(Found, usize)> = Vec::new();
        for f in self.found {
            let next = out.len();
            let at = *places.entry(f.who.address.to_lowercase()).or_insert(next);
            if at == next {
                let count = f.count;
                out.push((f, count));
                continue;
            }
            let (best, total) = &mut out[at];
            *total += f.count;
            // A name says more than none.
            let rank = |f: &Found| (f.count, !f.who.name.is_empty());
            if rank(&f) > rank(best) {
                *best = f;
            }
        }
        out.into_iter()
            .map(|(f, count)| Found { count, ..f })
            .collect()
    }
}

fn recipients(c: &Connection, root: &Path, id: i64) -> Result<Vec<Mailbox>> {
    let mut problem = None;
    for file in files_of(c, id)? {
        match message::read_head(&file.under(root)) {
            Ok(head) => {
                let fields = crate::header::Fields::read(&head).unwrap_or_default();
                let lists = ["To", "Cc", "Bcc"].map(|f| message::address_header(&fields, f));
                return Ok(message::people(lists.into_iter().flatten().collect()));
            }
            Err(e) => problem = Some(e),
        }
    }
    // One lost file must not hide the other results.
    if let Some(e) = problem {
        eprintln!("{e}");
    }
    Ok(Vec::new())
}

/// Calls `f` with each result, as soon as that is possible.
#[allow(clippy::missing_panics_doc)] // the `expect` follows a push
pub fn addresses(
    c: &Connection,
    root: &Path,
    search: &Search,
    o: &Options,
    mut f: impl FnMut(&Found) -> Result<()>,
) -> Result<()> {
    let mut tally = Tally::default();
    let mut from = c.prepare_cached("SELECT sender FROM message WHERE id = ?")?;
    search.messages(Window::default(), |id, _| {
        let mut people = Vec::new();
        if o.sender {
            let text: String = from.query_row([id], |r| r.get(0))?;
            people = message::people(message::address_list(text.as_bytes()));
        }
        if o.recipients {
            people.extend(recipients(c, root, id)?);
        }
        for who in people {
            // A name alone is not an address.
            if who.address.is_empty() {
                continue;
            }
            if o.dedup == Dedup::No {
                f(&Found { who, count: 1 })?;
            } else if tally.add(who) && o.dedup == Dedup::Mailbox && !o.count {
                f(tally.found.last().expect("just added"))?;
            }
        }
        Ok(())
    })?;
    match o.dedup {
        Dedup::Address => tally.by_address().iter().try_for_each(f),
        Dedup::Mailbox if o.count => tally.found.iter().try_for_each(f),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_most_common_form_of_an_address_wins() {
        let mut t = Tally::default();
        for (name, address) in [
            ("", "a@x"),
            ("Ann", "a@x"),
            ("B", "b@x"),
            ("Bob", "B@x"),
            ("Bob", "B@x"),
        ] {
            t.add(Mailbox {
                name: name.into(),
                address: address.into(),
            });
        }
        let shown: Vec<_> = t
            .by_address()
            .iter()
            .map(|f| (f.count, f.who.to_string()))
            .collect();
        assert_eq!(shown, [(2, "Ann <a@x>".into()), (3, "Bob <B@x>".into())]);
    }
}

//! Sets of message IDs. IDs are assigned densely from 1, so a bitmap of all
//! of them is small: 25 KB for 200,000 messages.

use rusqlite::Connection;
use rusqlite::functions::{Aggregate, Context, FunctionFlags};
use rusqlite::types::{FromSql, FromSqlResult, ValueRef};

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Set {
    words: Vec<u64>,
}

fn place(id: i64) -> (usize, u64) {
    let id = usize::try_from(id).expect("IDs are positive");
    (id / 64, 1 << (id % 64))
}

impl Set {
    pub fn insert(&mut self, id: i64) {
        let (i, bit) = place(id);
        if i >= self.words.len() {
            self.words.resize(i + 1, 0);
        }
        self.words[i] |= bit;
    }

    pub fn contains(&self, id: i64) -> bool {
        let (i, bit) = place(id);
        self.words.get(i).is_some_and(|w| w & bit != 0)
    }

    pub fn len(&self) -> usize {
        self.words.iter().map(|w| w.count_ones() as usize).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.words.iter().all(|w| *w == 0)
    }

    /// Keeps the IDs for which `f` is true.
    pub fn try_retain<E>(&mut self, mut f: impl FnMut(i64) -> Result<bool, E>) -> Result<(), E> {
        for i in 0..self.words.len() {
            let mut left = self.words[i];
            while left != 0 {
                let bit = left.trailing_zeros();
                left &= left - 1;
                if !f((i * 64) as i64 + i64::from(bit))? {
                    self.words[i] &= !(1 << bit);
                }
            }
        }
        Ok(())
    }

    /// Whether going through each ID beats going through all messages.
    pub fn is_sparse(&self) -> bool {
        self.len() < self.words.len() * 64 / 8
    }

    pub fn iter(&self) -> impl Iterator<Item = i64> + '_ {
        self.words.iter().enumerate().flat_map(|(i, &word)| {
            let mut left = word;
            std::iter::from_fn(move || {
                let bit = left.trailing_zeros();
                left &= left.checked_sub(1)?;
                Some((i * 64) as i64 + i64::from(bit))
            })
        })
    }

    pub fn and(&mut self, other: &Set) {
        self.words.truncate(other.words.len());
        self.combine(other, |a, b| a & b);
    }
    pub fn or(&mut self, other: &Set) {
        self.words
            .resize(self.words.len().max(other.words.len()), 0);
        self.combine(other, |a, b| a | b);
    }
    pub fn xor(&mut self, other: &Set) {
        self.words
            .resize(self.words.len().max(other.words.len()), 0);
        self.combine(other, |a, b| a ^ b);
    }
    pub fn remove(&mut self, other: &Set) {
        self.combine(other, |a, b| a & !b);
    }

    fn combine(&mut self, other: &Set, f: impl Fn(u64, u64) -> u64) {
        for (a, b) in self.words.iter_mut().zip(&other.words) {
            *a = f(*a, *b);
        }
    }
}

impl FromIterator<i64> for Set {
    fn from_iter<I: IntoIterator<Item = i64>>(ids: I) -> Self {
        let mut s = Set::default();
        ids.into_iter().for_each(|id| s.insert(id));
        s
    }
}

/// SQL aggregate `id_set(id)`. Collecting inside SQLite takes about half the
/// time of returning each row.
struct Collect;

impl Aggregate<Set, Vec<u8>> for Collect {
    fn init(&self, _: &mut Context<'_>) -> rusqlite::Result<Set> {
        Ok(Set::default())
    }
    fn step(&self, ctx: &mut Context<'_>, set: &mut Set) -> rusqlite::Result<()> {
        set.insert(ctx.get(0)?);
        Ok(())
    }
    fn finalize(&self, _: &mut Context<'_>, set: Option<Set>) -> rusqlite::Result<Vec<u8>> {
        let words = set.unwrap_or_default().words;
        Ok(words.iter().flat_map(|w| w.to_le_bytes()).collect())
    }
}

pub fn register(c: &Connection) -> rusqlite::Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    c.create_aggregate_function("id_set", 1, flags, Collect)
}

impl FromSql for Set {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let (words, _) = value.as_blob()?.as_chunks::<8>();
        Ok(Set {
            words: words.iter().map(|w| u64::from_le_bytes(*w)).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn agrees_with_btreeset() {
        let lists: [&[i64]; 5] = [
            &[],
            &[1],
            &[63, 64, 127, 128],
            &[1, 64, 5000],
            &[2, 63, 128, 4999, 5000],
        ];
        for a in lists {
            for b in lists {
                let (x, y): (BTreeSet<_>, BTreeSet<_>) =
                    (a.iter().copied().collect(), b.iter().copied().collect());
                let check = |f: fn(&mut Set, &Set), want: BTreeSet<i64>| {
                    let mut s: Set = a.iter().copied().collect();
                    f(&mut s, &b.iter().copied().collect());
                    assert!(s.iter().eq(want.iter().copied()), "{a:?} {b:?} {want:?}");
                    assert_eq!((s.len(), s.is_empty()), (want.len(), want.is_empty()));
                    assert!((0..6000).all(|i| s.contains(i) == want.contains(&i)));
                };
                check(Set::and, &x & &y);
                check(Set::or, &x | &y);
                check(Set::xor, &x ^ &y);
                check(Set::remove, &x - &y);
            }
        }
    }

    #[test]
    fn collected_by_sqlite() {
        let c = Connection::open_in_memory().unwrap();
        register(&c).unwrap();
        let get = |sql: &str| -> Set { c.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert!(get("SELECT id_set(1) WHERE 0").is_empty());
        let want: Set = [1, 64, 700].into_iter().collect();
        assert_eq!(
            get("SELECT id_set(column1) FROM (VALUES(700),(1),(64),(1))"),
            want
        );
        let mut some = want.clone();
        some.try_retain(|id| Ok::<_, ()>(id != 64)).unwrap();
        assert!(some.iter().eq([1, 700]));
    }
}

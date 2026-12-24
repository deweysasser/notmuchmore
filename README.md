# notmuchmore

A mail indexer that works like [notmuch](https://notmuchmail.org), written from
scratch in Rust on SQLite FTS5. It reads notmuch's configuration file and dumps.
It keeps its own index and does not touch notmuch's.

## Status

Milestone 1. Works: `new`, `search`, `count`, `tag`, `dump`, `restore`, `config`.

Not there yet: `show`, `reply`, `insert`, `address`, `reindex`, `compact`, and
the query terms `date:`, `lastmod:`, `query:`, `sexp:`, `thread:{…}`, regular
expressions, `NEAR` and `ADJ`. Using one of these terms is an error, never a
silently wrong result.

## Moving from notmuch

    cargo build --release
    notmuch dump --output=tags.dump
    notmuchmore new --no-hooks
    notmuchmore restore --input=tags.dump

`~/.notmuch-config` is used as it is. The index is
`<mail>/.notmuch/notmuchmore.db`, next to notmuch's `xapian/`. If
`maildir.synchronize_flags` is on, as it is by default, both programs rename
mail files to match tags, so run `new` in the other one afterwards.

## Tests

    cargo test
    NOTMUCH_REF=/usr/bin/notmuch tests/diff/run.py          # small built-in corpus
    NOTMUCH_REF=/usr/bin/notmuch tests/diff/run.py --mail ~/mail --words invoice
    tests/diff/idfuzz.py /usr/bin/notmuch target/release/notmuchmore /tmp/idfuzz 1

`run.py` runs both programs on the same mail and compares every output.
Intended differences are in `tests/diff/allowed.json`. With `--mail` it works on
hard links to your mail and changes nothing in the original folder.

The design and its reasons are in `docs/specs/`.

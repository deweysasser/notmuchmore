# notmuchmore

A mail indexer that works like [notmuch](https://notmuchmail.org), written from
scratch in Rust on SQLite FTS5. It reads notmuch's configuration file and dumps.
It keeps its own index and does not touch notmuch's.

## Status

All of notmuch's commands and query terms work, and it can stand in for the
`notmuch` program: link or copy it to that name. Output is meant to be the same
as that of 0.40, apart from the differences listed in
`tests/diff/allowed.json`.

Not there:

- Decryption and signature checks. Encrypted parts are shown as encrypted, and
  `--decrypt` and `--verify` have no effect.
- libnotmuch. Programs that use the library instead of the command need the
  real one, and they see notmuch's index, not this one: afew, alot, lieer,
  muchsync, astroid, and the notmuch backends of neomutt, aerc and meli.
  notmuch-emacs, notmuch-mutt, bower and `notmuch new` hooks use the command
  and work.
- Other programs that come with notmuch. If they are installed,
  `notmuchmore git` runs them. `notmuch-git` works through the command, except
  that with python3-notmuch2 installed it asks notmuch's own index whether a
  message exists.

## Install

Download a binary from the GitHub releases page: Linux (static, musl) and macOS,
each for amd64 and arm64. A container image is at
`ghcr.io/deweysasser/notmuchmore`. Or build it:

    cargo install --git https://github.com/deweysasser/notmuchmore

## Moving from notmuch

    cargo build --release
    notmuch dump --output=tags.dump
    notmuchmore new --no-hooks
    notmuchmore restore --input=tags.dump
    notmuchmore restore --input=tags.dump --include=config   # only your own dump

The last step is for settings kept in notmuch's database. Without it, `restore`
applies tags, properties and saved searches, and names each setting it left out.

`~/.notmuch-config` is used as it is. The index is
`<mail>/.notmuch/notmuchmore.db`, next to notmuch's `xapian/`. Recent changes can
be in `notmuchmore.db-wal`, so copy both files or, better, use `dump`. If
`maildir.synchronize_flags` is on, as it is by default, both programs rename
mail files to match tags, so run `new` in the other one afterwards.

## Metrics

Each command can report metrics to StatsD and OpenTelemetry (OTLP), with the
template's `stats` module (see `README-TEMPLATE.md`, Metrics). The template's
Prometheus endpoint is left out: a command doesn't live long enough to be scraped.
Both are off unless switched on, by an option before the command or its
environment variable (the option wins):

| Option | Environment | |
|---|---|---|
| `--statsd[=HOST[:PORT]]` | `STATSD_ADDR` | StatsD over UDP, DogStatsD tags; default `localhost:8125` |
| `--otlp-metrics=URL` | `OTEL_EXPORTER_OTLP_METRICS_ENDPOINT` | OTLP/HTTP, e.g. `http://localhost:4318/v1/metrics` |
| `--stats-prefix=PREFIX` | `STATS_PREFIX` | Prefix for every name; default `notmuchmore` |

The environment variables also take `true`/`false`, so setting `STATSD_ADDR=true`
once reports every run, including those made by a mail client. Metrics:

- `command.duration` (histogram, seconds), tagged `command` (`new`, `search`, …)
  and `status` (`ok`, or `error` for any exit but 0).
- `new.files` (counter), tagged `change`: `processed`, `added`, `removed`,
  `renamed`, `errors`, as in `new`'s report.

If a backend can't start (a malformed URL, a StatsD host that doesn't resolve) the
command doesn't run, and the exit code is 1; `insert` exits 75 instead, so the mail
server tries again later. Measurements are flushed before the program exits, waiting
at most 5 seconds for an OTLP collector.

## Building and releases

The build, CI and release come from the
[rust-program](https://github.com/deweysasser/rust-program) template; see
`README-TEMPLATE.md` (`make`, `make test`, `make vet`, `make deny`, `make image`).
The version comes from `git describe`. Pushing a `v1.2.3` tag builds the release.
To take in changes to the template:

    git remote add template https://github.com/deweysasser/rust-program
    git fetch template && git merge template/main

Commit messages follow Conventional Commits (`make hooks` installs a check); the
release notes are made from them.

## Tests

    cargo test
    tests/diff/docker.sh                                    # against notmuch 0.40 in docker
    tests/diff/docker.sh --base debian:sid                  # against the newest packaged notmuch
    NOTMUCH_REF=/usr/bin/notmuch tests/diff/run.py          # small built-in corpus
    NOTMUCH_REF=/usr/bin/notmuch tests/diff/run.py --mail ~/mail --words invoice
    python3 tests/diff/idfuzz.py /usr/bin/notmuch target/release/notmuchmore /tmp/idfuzz 1

`run.py` runs both programs on the same mail and compares every output, order
included. Intended differences are in `tests/diff/allowed.json`, with the exact
output expected. With `--mail` it works on
hard links to your mail and changes nothing in the original folder.

`compact` needs free space for a copy of the index, there and in `/var/tmp`
(or `$SQLITE_TMPDIR`).

The design and its reasons are in `docs/specs/`.

## License

MIT. See `LICENSE`.

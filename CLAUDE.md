# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

notmuchmore: a mail indexer that works like notmuch, in Rust on SQLite FTS5. Output is meant to
match notmuch 0.40, apart from `tests/diff/allowed.json`. The design is in `docs/specs/`.

Built from the rust-program template (github.com/deweysasser/rust-program, remote `template`).
Keep its build, CI and release behaviour; take its changes with `git merge template/main`.

## Common Commands

```bash
make              # release build
make test         # cargo test
make vet          # cargo fmt --check + clippy --all-targets -D warnings (pedantic is on)
make deny         # cargo-deny (install with `make tools`)
make image        # container image
make hooks        # pre-commit and commit-msg hooks
tests/diff/docker.sh   # compare with notmuch 0.40 in docker
```

## Architecture

- **main.rs / cli.rs**: notmuch's command line, parsed by hand to match it; `notmuch --version`
  when run as `notmuch`. The version comes from `build.rs` (`APP_VERSION`).
- **store.rs**: the SQLite index; **lock.rs** the lock shared with other processes.
- **new.rs, scan.rs, maildir.rs, insert.rs, reindex.rs**: finding and indexing mail.
- **message.rs, header.rs, text.rs, fields.rs**: parsing mail into indexable text;
  `crates/fts5-pretok` is the FTS5 tokenizer.
- **query.rs, sexp.rs, when.rs, date.rs**: the query languages and dates.
- **search.rs, show.rs, address.rs, reply.rs, render.rs, emit.rs**: output.
- **dump.rs, tagop.rs, config.rs, hooks.rs, setup.rs**: the rest of notmuch's commands.
- **stats/**: the template's metrics module, kept close to the template's so its changes
  merge. It differs in `StatsArgs` (no clap) and in leaving out Prometheus (`prometheus.rs`
  deleted, by Dewey's decision: no endpoints in a CLI; `hyper` stays only for `hyper::Uri`). `cli.rs` (`Metrics`)
  reads the options and env vars, and only when one is set starts a Tokio runtime for the
  backends and a `tracing` subscriber for their warnings; the command itself stays synchronous.
  `tests/stats.rs` runs the binary.

## Development process

- All new features on a feature branch, merged via PR.
- After creating a PR, watch the GitHub Actions runs and fix failures until they pass.
- Always request a review from Copilot when creating a PR.
- Commits use Conventional Commits (enforced by a commit-msg hook); `type!:` marks breaking changes.

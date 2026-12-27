# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Template for Rust CLI programs, the counterpart of github.com/deweysasser/golang-program. Flags,
environment variables, log layouts, exit codes and the release process are deliberately identical
between the two; change both together.

## Common Commands

```bash
make              # release build
make test         # cargo test
make vet          # cargo fmt --check + clippy --all-targets -D warnings (pedantic is on)
make deny         # cargo-deny (install with `make tools`)
make image        # container image
cargo test --test logging            # one test file
cargo test -- logs_are_json          # one test by name
```

## Architecture

- **main.rs**: only process setup. Builds `App` from `std::env::args_os()`, installs its
  `Dispatch` as the global default and `tracing_log::LogTracer`, starts a multi-thread Tokio
  runtime, runs with a `CancellationToken` from `signals::watch`, and maps the exit status.
- **lib.rs**: `App::new(args, Io)` parses with clap and builds the logger; returns `Err(code)` after
  help/version (0) or a usage error (2), written to the injected streams. `App::run(cancel)` runs the
  command; an error is logged and returns 1. `VERSION` comes from `build.rs`.
- **cli.rs**: `Cli` (root): flattened `LoggingArgs` (all `global = true`), `Option<Command>`, and the
  flattened default command's args. `bin_name` is pinned so usage text doesn't depend on argv[0].
  Do not add `args_conflicts_with_subcommands`: it breaks global flags placed before the command.
- **commands/**: `Context { stdout, cancel }` and the `Run` trait (object-safe, boxed future).
- **logging.rs**: `LoggingArgs`, `LogFormat`, `LogTarget`; `Schema` per target (field names, level
  mapping, extra fields); `JsonFormat` is a custom `FormatEvent` writing flat JSON with
  `serde_json` (`preserve_order`), merging span fields recorded by `JsonFields`.
  Console format is tracing-subscriber's default formatter.
- **stats/**: `StatsArgs` (`--statsd`, `--prometheus`, `--otlp-metrics`, `--stats-prefix`, each with
  an env var). `count`/`gauge`/`observe`/`since` fan out to the current backends in a process-wide
  `RwLock` (none = no-op). `start(&Config)` enables all or none; `Running::close` resets and flushes.
  `App::run` starts them before the command (failure exits 1) and closes them after.
  Backends: statsd.rs (buffered UDP, flush task), prometheus.rs (`prometheus` crate registry, hyper
  HTTP/1 server, label set fixed at first use), otlp.rs (OTel SDK, OTLP/HTTP with blocking reqwest:
  build and shutdown run in `spawn_blocking`; rustls with aws-lc-rs for post-quantum key exchange;
  don't switch to `ring`, which rustls deprecates for lacking it). `switch_addr` gives bare
  `--statsd`/`--prometheus` their defaults (`localhost:8125`, `:9464`).
- **io.rs**: `Output` is a cloneable `Arc<Mutex<dyn Write + Send>>` that also implements `MakeWriter`;
  `Io::captured()` for tests.
- **signals.rs**: first SIGINT/SIGTERM cancels the token and is recorded; a second exits 128+N.
  `exit_status` maps a failing command to 128+N.

Logs go to stderr, program output to stdout. No global logging state is mutated except in main.rs.
The metrics backends are process-wide; unit tests in `stats` serialize on a lock, and CLI metrics
tests (`tests/stats.rs`) run the binary.

## Testing

- `tests/common::run(args)` runs in-process: logger installed with `dispatcher::with_default`,
  current-thread runtime, so tests are parallel-safe.
- `tests/logging.rs` pins each target's JSON layout and asserts every `LogTarget` variant has a case.
- `tests/binary.rs` uses `env!("CARGO_BIN_EXE_rust-program")` for real-process tests, including SIGINT → 130.

## Development process

- All new features on a feature branch, merged via PR.
- After creating a PR, watch the GitHub Actions runs and fix failures until they pass.
- Always request a review from Copilot when creating a PR.
- Commits use Conventional Commits (enforced by a commit-msg hook); `type!:` marks breaking changes.

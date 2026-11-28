# Notes for coding agents

## Rules the code must keep

- A file's contents are never modified, and nothing is ever deleted.
- With `--read-only`, nothing is written: no extended attributes, no cache
  file.
- A library that cannot hold extended attributes is never written to; its
  identities go to the cache file on this machine.
- The cache never returns one file's identity for another: rows are keyed by
  volume ID and path, and a volume with no ID is not cached.
- Only the folders named in the config or on the command line are walked.

## Working on it

- `cargo fmt`, `cargo test` and `cargo clippy --all-targets` must all be
  clean before a change is done.
- Integration tests run the real binary against temporary folders. They set
  `XDG_STATE_HOME` and pass `--config`, so they never touch the user's own
  config or cache. New tests must do the same.
- The cache needs each file's volume ID, which a temp folder may not have.
  Tests supply one with `CROOKSYNC_TEST_VOLUME=<id>:<folder>` (see
  `src/volume.rs`); it is for tests only.
- `cargo nas` builds the static x86_64 musl binary (see `.cargo/config.toml`).
- Keep the repository free of machine names, host paths and anything else
  about a particular installation. That belongs in a local, untracked file
  (`CLAUDE.local.md`, which is gitignored).

## Stored formats

Each has its own version number, bumped only for a change an older build
could not read correctly:

- the extended attribute `user.crooksync.id` (`VERSION` in `src/meta.rs`)
- the cache file (`SCHEMA` in `src/cache.rs`)
- the `scan --json` record (`v` field)

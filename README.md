# crooksync

A utility for syncing the best copies of works between media collections that
may have different naming conventions, organization and curation.

## Build

You need a Rust toolchain (edition 2024).

```sh
cargo build --release          # for this machine
cargo test
```

For a NAS or another x86_64 Linux machine without a toolchain, build a static
binary and copy it over:

```sh
uv tool install cargo-zigbuild   # once; also needs `zig` on PATH
rustup target add x86_64-unknown-linux-musl
cargo nas
# -> target/x86_64-unknown-linux-musl/release/crooksync
```

## Set up

Copy `config.example.toml` to `~/.config/crooksync/config.toml` and edit it.
Only `[local]` is required:

```toml
[local]
roots = ["/srv/library/films", "/srv/library/series"]
```

A different file can be given with `--config <file>` or `$CROOKSYNC_CONFIG`.

Only files with the extensions listed under `[scan]` are looked at; see the
example config for the defaults and the other settings.

## Libraries

Every command takes libraries, written in one of three ways:

| Argument | Meaning |
| --- | --- |
| `local` | The folders under `[local]` in the config. |
| a name, such as `other` | The folders under `[peer.other]` in the config. |
| a path containing a slash, such as `./stuff` or `/mnt/usb` | That folder, with no config entry needed. |

## Usage

Scan a library. The first run hashes every file; later runs only hash what
is new or has changed.

```sh
crooksync scan local
crooksync scan /mnt/usb
```

Report files that two libraries have in common, or that one library holds
more than once:

```sh
crooksync dupes local /mnt/usb
crooksync dupes local
```

`dupes` scans the libraries first, so there is no need to run `scan` before
it. The report is text by default; `--csv` and `--json` give the same report
for other programs. `scan --json` prints one record per file.

Print the identity of single files, without storing anything:

```sh
crooksync id some-file.mkv
```

Run `crooksync <command> --help` for every option.

## Where identities are kept

By default an identity is stored on the file itself, as the extended
attribute `user.crooksync.id`. This does not touch the file's contents or
its modification time, and it follows the file when it is renamed or moved
within the same filesystem.

Some filesystems cannot hold extended attributes (exFAT, for example). For a
library other than `local`, crooksync notices this and keeps the identities
in a cache file on this machine instead, under `~/.local/state/crooksync/`
(or `$XDG_STATE_HOME/crooksync/`). Nothing is then written to that drive. A
peer's `store` setting in the config can force either behaviour.

The cache tells drives apart by their volume ID, which it can only find on
Linux for now. A drive with no ID is not cached; scan it with `--read-only`.

With `--read-only`, nothing is written anywhere: stored identities are still
used, but new ones are not saved.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success. |
| 1 | The run finished, but some files could not be read. |
| 2 | The run could not be carried out. |

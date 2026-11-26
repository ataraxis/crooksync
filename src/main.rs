mod config;
mod identity;
mod library;
mod meta;

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use config::Config;
use library::mounted::MountedLibrary;
use library::{FileRecord, Library, ScanOptions, ScanOutcome};

/// Sync the best copies of works between media collections.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Config file [default: $CROOKSYNC_CONFIG, then ~/.config/crooksync/config.toml]
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Walk a library, hash new or changed files and cache their identities
    Scan {
        #[arg(help = LIBRARY_HELP)]
        library: String,
        /// Print one JSON record per file on standard output
        #[arg(long)]
        json: bool,
        /// Hash every file, even where a valid identity is already stored
        #[arg(long)]
        rehash: bool,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Report identities shared by two libraries, or held twice within one
    Dupes {
        #[arg(help = LIBRARY_HELP)]
        a: String,
        #[arg(help = LIBRARY_HELP)]
        b: Option<String>,
        #[command(flatten)]
        common: CommonArgs,
    },
    /// Print the identity of single files, without reading or writing xattrs
    Id {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

#[derive(Args)]
struct CommonArgs {
    /// Write nothing to the library: identities are not stored for next time
    #[arg(long)]
    read_only: bool,
    /// Files hashed at once [default: scan.jobs from the config]
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    jobs: Option<u32>,
}

const LIBRARY_HELP: &str =
    "`local`, a peer named in the config, or the path of a folder (with a slash)";

/// Exit code when some files could not be read; the rest were scanned.
const EXIT_FILE_ERRORS: u8 = 1;
/// Exit code for a config or self-test failure: nothing was scanned.
const EXIT_FATAL: u8 = 2;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("crooksync: {err:#}");
            ExitCode::from(EXIT_FATAL)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let config = Config::load(cli.config.as_deref())?;
    match &cli.command {
        Command::Scan {
            library,
            json,
            rehash,
            common,
        } => {
            let opts = ScanOptions {
                read_only: common.read_only,
                rehash: *rehash,
                jobs: common.jobs.map_or(config.scan.jobs, |n| n as usize),
            };
            scan(&config, library, &opts, *json)
        }
        Command::Dupes { a, b, .. } => {
            for library in std::iter::once(a).chain(b) {
                config.resolve(library)?;
            }
            bail!("dupes is not implemented yet");
        }
        Command::Id { files } => {
            print_identities(files, config.identity.sample_bytes)?;
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn scan(config: &Config, library: &str, opts: &ScanOptions, json: bool) -> Result<ExitCode> {
    let library = MountedLibrary::new(config.resolve(library)?, config)?;
    library.check(opts)?;

    let started = Instant::now();
    let broken_pipe = AtomicBool::new(false);
    let summary = library.scan(opts, &|record: FileRecord| {
        if matches!(record.outcome, ScanOutcome::Error | ScanOutcome::Unstable) {
            let reason = record.error.as_deref().unwrap_or("unknown");
            eprintln!("crooksync: {}: {reason}", record.absolute_path().display());
        }
        if json {
            let line = serde_json::to_string(&record).expect("a record is plain JSON");
            // One locked write per record keeps lines from interleaving.
            if writeln!(io::stdout().lock(), "{line}").is_err() {
                broken_pipe.store(true, Ordering::Relaxed);
            }
        }
    })?;
    if broken_pipe.load(Ordering::Relaxed) {
        bail!("could not write the records to standard output");
    }

    let s = &summary;
    eprint!(
        "{}: {} files: {} hashed, {} cached, {} links, {} unstable, {} errors",
        library.name(),
        s.files(),
        s.hashed,
        s.cached,
        s.links,
        s.unstable,
        s.errors
    );
    if s.store_failures > 0 {
        eprint!("; {} identities could not be stored", s.store_failures);
    }
    eprintln!("; {:.1}s", started.elapsed().as_secs_f64());

    Ok(if s.errors > 0 {
        ExitCode::from(EXIT_FILE_ERRORS)
    } else {
        ExitCode::SUCCESS
    })
}

fn print_identities(files: &[PathBuf], sample: u64) -> Result<()> {
    for path in files {
        let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
        let size = file.metadata()?.len();
        let id = identity::hash_file(&file, size, sample)
            .with_context(|| format!("cannot read {}", path.display()))?;
        println!("{id}  {}", path.display());
    }
    Ok(())
}

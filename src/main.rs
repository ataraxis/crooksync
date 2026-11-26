mod config;
mod identity;
mod library;
mod meta;
mod report;

use std::fs::File;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};

use config::Config;
use library::mounted::MountedLibrary;
use library::{FileRecord, Library, ScanOptions, ScanOutcome, ScanSummary};
use report::{Index, Report};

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
        /// Print the report as CSV, one row per path
        #[arg(long, conflicts_with = "json")]
        csv: bool,
        /// Print the report as JSON, one object per identity
        #[arg(long)]
        json: bool,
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
    let options = |common: &CommonArgs, rehash: bool| ScanOptions {
        read_only: common.read_only,
        rehash,
        jobs: common.jobs.map_or(config.scan.jobs, |n| n as usize),
    };
    match &cli.command {
        Command::Scan {
            library,
            json,
            rehash,
            common,
        } => scan(&config, library, &options(common, *rehash), *json),
        Command::Dupes {
            a,
            b,
            csv,
            json,
            common,
        } => {
            let format = match (csv, json) {
                (true, _) => Format::Csv,
                (_, true) => Format::Json,
                _ => Format::Text,
            };
            dupes(&config, a, b.as_deref(), &options(common, false), format)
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

    let broken_pipe = AtomicBool::new(false);
    let summary = scan_library(&library, opts, &|record| {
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
    Ok(exit_code(summary.errors))
}

enum Format {
    Text,
    Csv,
    Json,
}

fn dupes(
    config: &Config,
    a: &str,
    b: Option<&str>,
    opts: &ScanOptions,
    format: Format,
) -> Result<ExitCode> {
    // Both libraries are resolved and checked before either is scanned, so
    // a missing drive is found out before the long part starts.
    let specs = std::iter::once(a)
        .chain(b)
        .map(|library| config.resolve(library))
        .collect::<Result<Vec<_>>>()?;
    let mut libraries = Vec::new();
    for spec in specs {
        let library = MountedLibrary::new(spec, config)?;
        library.check(opts)?;
        libraries.push(library);
    }

    let mut errors = 0;
    let mut indexes = Vec::new();
    for library in &libraries {
        let records = Mutex::new(Vec::new());
        let summary = scan_library(library, opts, &|record| {
            records.lock().expect("no sink panics").push(record);
        })?;
        errors += summary.errors;
        let records = records.into_inner().expect("no sink panics");
        indexes.push(Index::build(library.name(), records));
    }

    let report = match indexes.as_slice() {
        [a] => Report::within(a),
        [a, b] => Report::between(a, b),
        _ => unreachable!("one or two libraries"),
    };
    let mut out = io::BufWriter::new(io::stdout().lock());
    match format {
        Format::Text => report.write_text(&mut out),
        Format::Csv => report.write_csv(&mut out),
        Format::Json => report.write_json(&mut out),
    }
    .and_then(|()| out.flush())
    .context("could not write the report to standard output")?;
    eprintln!("{}", report.summary);

    Ok(exit_code(errors))
}

/// Scans one library, reporting files that could not be identified and then
/// the totals on standard error. Every record also goes to `sink`.
fn scan_library(
    library: &dyn Library,
    opts: &ScanOptions,
    sink: &(dyn Fn(FileRecord) + Sync),
) -> Result<ScanSummary> {
    let started = Instant::now();
    let summary = library.scan(opts, &|record: FileRecord| {
        if matches!(record.outcome, ScanOutcome::Error | ScanOutcome::Unstable) {
            let reason = record.error.as_deref().unwrap_or("unknown");
            eprintln!("crooksync: {}: {reason}", record.absolute_path().display());
        }
        sink(record);
    })?;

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
    Ok(summary)
}

fn exit_code(errors: u64) -> ExitCode {
    if errors > 0 {
        ExitCode::from(EXIT_FILE_ERRORS)
    } else {
        ExitCode::SUCCESS
    }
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

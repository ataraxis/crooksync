mod config;
mod identity;
mod meta;

use std::fs::File;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use config::Config;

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
    },
    /// Report identities shared by two libraries, or held twice within one
    Dupes {
        #[arg(help = LIBRARY_HELP)]
        a: String,
        #[arg(help = LIBRARY_HELP)]
        b: Option<String>,
    },
    /// Print the identity of single files, without reading or writing xattrs
    Id {
        #[arg(required = true, value_name = "FILE")]
        files: Vec<PathBuf>,
    },
}

const LIBRARY_HELP: &str =
    "`local`, a peer named in the config, or the path of a folder (with a slash)";

/// Exit code for a config or self-test failure: nothing was scanned.
const EXIT_FATAL: u8 = 2;

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("crooksync: {err:#}");
            ExitCode::from(EXIT_FATAL)
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    let libraries = match &cli.command {
        Command::Scan { library } => vec![library],
        Command::Dupes { a, b } => std::iter::once(a).chain(b).collect(),
        Command::Id { files } => return print_identities(files, config.identity.sample_bytes),
    };
    for library in libraries {
        config.resolve(library)?;
    }
    bail!("scanning is not implemented yet");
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

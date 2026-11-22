use clap::Parser;

/// Sync the best copies of works between media collections.
#[derive(Parser)]
#[command(version, about)]
struct Cli {}

fn main() {
    Cli::parse();
}

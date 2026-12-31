mod bench;
mod report;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

/// One place to send heavy work, made of the computers you already have.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Measure this machine and write a report
    Bench {
        /// Where to write the report [default: sobras-<host>.json]
        #[arg(long)]
        out: Option<PathBuf>,
        /// The folder whose disk is measured, with up to 1 GiB that is removed after
        #[arg(long, default_value = ".")]
        disk: PathBuf,
    },
}

fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Bench { out, disk } => {
            let report = bench::run(&disk)?;
            let out = out.unwrap_or_else(|| format!("sobras-{}.json", report.machine.host).into());
            std::fs::write(&out, serde_json::to_string_pretty(&report)? + "\n")
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
            print!("{report}");
            println!("\nreport    {}", out.display());
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sobras: {error}");
            ExitCode::FAILURE
        }
    }
}

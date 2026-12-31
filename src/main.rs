mod awake;
mod bench;
mod compare;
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
        /// Measure the network too, to a machine that runs `sobras listen`
        #[arg(long, value_name = "ADDRESS")]
        peer: Option<String>,
    },
    /// Put the reports of several machines side by side, and add them up
    Compare {
        #[arg(required = true)]
        reports: Vec<PathBuf>,
    },
    /// Wait for other machines to measure the network to this one
    Listen {
        /// The address and port to listen on
        #[arg(default_value_t = format!("0.0.0.0:{}", bench::net::PORT))]
        address: String,
    },
}

fn run(cli: Cli) -> Result<()> {
    if !matches!(cli.command, Command::Compare { .. }) && !awake::stay() {
        eprintln!("this machine may go to sleep in the middle: keep it unlocked");
    }
    match cli.command {
        Command::Bench { out, disk, peer } => {
            let report = bench::run(&disk, peer.as_deref())?;
            let out = out.unwrap_or_else(|| format!("sobras-{}.json", report.machine.host).into());
            std::fs::write(&out, serde_json::to_string_pretty(&report)? + "\n")
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
            print!("{report}");
            println!("\nreport    {}", out.display());
        }
        Command::Compare { reports } => compare::run(&reports)?,
        Command::Listen { address } => bench::net::listen(&address)?,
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

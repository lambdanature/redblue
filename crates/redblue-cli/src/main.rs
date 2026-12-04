//! The `redblue` command: seal, verify and unseal files.

mod exit;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::{Parser, Subcommand};
use redblue::Status;

const AFTER_HELP: &str = "\
Exit codes of `redblue verify` (with several files, the most serious wins,
in this order: 3, 1, 4, 5, 2, 0):
  0   all files valid
  1   at least one corrupt
  4   at least one damaged seal (not sealed, possibly corrupt seal)
  5   at least one sealed by an unsupported version of redblue
  2   at least one not sealed
  3   a file could not be checked (I/O error)
  64  usage error

`seal` and `unseal` exit with 0 if every file succeeded, 3 otherwise.

A sealed file that was cut short reports \"not sealed\". For archives you
know are sealed, treat any non-zero exit as a problem.";

/// Seal files with an embedded BLAKE3 digest, and verify them later.
#[derive(Parser)]
#[command(name = "redblue", version, after_help = AFTER_HELP)]
struct Cli {
    /// Print nothing; only the exit code tells the result.
    #[arg(short, long, global = true)]
    quiet: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Append a seal to each file.
    Seal {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Check each file's seal.
    Verify {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Remove the seal from each file.
    Unseal {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

fn status_word(s: Status) -> &'static str {
    match s {
        Status::Valid => "valid",
        Status::Corrupt => "corrupt",
        Status::DamagedSeal => "not sealed (possibly corrupt seal)",
        Status::UnsupportedVersion => "unsupported version",
        Status::NotSealed => "not sealed",
    }
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            let code = match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => 0,
                _ => exit::USAGE,
            };
            return ExitCode::from(code as u8);
        }
    };
    let quiet = cli.quiet;
    let report = |path: &Path, word: &str| {
        if !quiet {
            // A closed stdout must not stop the remaining files.
            let _ = writeln!(std::io::stdout().lock(), "{}: {word}", path.display());
        }
    };
    let fail = |path: &Path, e: redblue::Error| {
        if !quiet {
            let _ = writeln!(std::io::stderr().lock(), "redblue: {}: {e}", path.display());
        }
        exit::ERROR
    };

    let codes: Vec<i32> = match &cli.cmd {
        Cmd::Verify { files } => files
            .iter()
            .map(|f| match redblue::verify(f) {
                Ok(s) => {
                    report(f, status_word(s));
                    exit::status_code(s)
                }
                Err(e) => fail(f, e),
            })
            .collect(),
        Cmd::Seal { files } => files
            .iter()
            .map(|f| match redblue::seal(f) {
                Ok(()) => {
                    report(f, "sealed");
                    exit::VALID
                }
                Err(e) => fail(f, e),
            })
            .collect(),
        Cmd::Unseal { files } => files
            .iter()
            .map(|f| match redblue::unseal(f) {
                Ok(()) => {
                    report(f, "unsealed");
                    exit::VALID
                }
                Err(e) => fail(f, e),
            })
            .collect(),
    };
    ExitCode::from(exit::worst(codes) as u8)
}

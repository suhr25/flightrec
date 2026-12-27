//! Command-line interface for flightrec.

// Replay diagnostics keep several owned strings on `FlightrecError`, which
// exceeds clippy's default size threshold for `Result`.
#![allow(clippy::result_large_err)]

mod commands;
mod runner;

use std::io::{self, IsTerminal};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use flightrec_core::format::OutputFormat;

use commands::diff::DiffArgs;
use commands::fork::ForkArgs;
use commands::inspect::InspectArgs;
use commands::record::RecordArgs;
use commands::replay::ReplayArgs;

/// Successful command completion.
pub const EXIT_SUCCESS: u8 = 0;
/// A regression or check command reported a failure.
pub const EXIT_CHECK_FAILED: u8 = 1;
/// Invalid usage or a runtime error.
pub const EXIT_ERROR: u8 = 2;

#[derive(Debug, Parser)]
#[command(
    name = "flightrec",
    version,
    about = "Record, inspect, diff, and replay LLM and MCP traffic",
    arg_required_else_help = true
)]
struct Cli {
    /// When to emit ANSI colors in terminal output.
    #[arg(long, global = true, value_enum, default_value_t = ColorWhen::Auto)]
    color: ColorWhen,

    /// Include extra per-step details in formatted output.
    #[arg(short, long, global = true)]
    verbose: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect a recorded cassette.
    Inspect(InspectArgs),
    /// Compare two cassettes and apply CI regression gates.
    Diff(DiffArgs),
    /// Record live LLM and MCP traffic into a cassette.
    Record(RecordArgs),
    /// Replay a recorded cassette offline.
    Replay(ReplayArgs),
    /// Replay a cassette prefix, then record live traffic.
    Fork(ForkArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ColorWhen {
    Auto,
    Always,
    Never,
}

impl ColorWhen {
    fn enabled(self, format: OutputFormat) -> bool {
        if format != OutputFormat::Terminal {
            return false;
        }
        match self {
            Self::Always => true,
            Self::Never => false,
            Self::Auto => io::stdout().is_terminal(),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => ExitCode::from(code),
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(EXIT_ERROR)
        }
    }
}

fn run(cli: Cli) -> flightrec_core::Result<u8> {
    match cli.command {
        Commands::Inspect(args) => {
            let format = args.format;
            commands::inspect::run(args, cli.color.enabled(format), cli.verbose)?;
            Ok(EXIT_SUCCESS)
        }
        Commands::Diff(args) => {
            let format = args.format;
            commands::diff::run(args, cli.color.enabled(format), cli.verbose)
        }
        Commands::Record(args) => commands::record::run(args),
        Commands::Replay(args) => commands::replay::run(args),
        Commands::Fork(args) => commands::fork::run(args),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_are_aligned() {
        assert_eq!(flightrec_core::version(), flightrec_proxy::core_version());
    }

    #[test]
    fn color_is_disabled_for_non_terminal_formats() {
        assert!(!ColorWhen::Always.enabled(OutputFormat::Json));
        assert!(!ColorWhen::Always.enabled(OutputFormat::Markdown));
        assert!(ColorWhen::Always.enabled(OutputFormat::Terminal));
        assert!(!ColorWhen::Never.enabled(OutputFormat::Terminal));
    }

    #[test]
    fn exit_codes_match_cli_contract() {
        assert_eq!(EXIT_SUCCESS, 0);
        assert_eq!(EXIT_CHECK_FAILED, 1);
        assert_eq!(EXIT_ERROR, 2);
    }
}

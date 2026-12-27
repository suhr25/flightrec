//! `flightrec inspect` — render a cassette summary or a single step.

use std::path::PathBuf;

use clap::Args;
use flightrec_core::format::{format_cassette, format_step, FormatOptions, OutputFormat};
use flightrec_core::Cassette;

/// Default preview length used by `flightrec inspect`.
pub const DEFAULT_MAX_PREVIEW: usize = 240;

/// Arguments for `flightrec inspect`.
#[derive(Debug, Args)]
pub struct InspectArgs {
    /// Cassette JSON file to inspect.
    pub cassette: PathBuf,

    /// Output encoding.
    #[arg(long, value_name = "FORMAT", default_value = "terminal")]
    pub format: OutputFormat,

    /// Inspect a single zero-based step in detail.
    #[arg(long, value_name = "INDEX")]
    pub step: Option<usize>,

    /// Include truncated request and response body previews.
    #[arg(long)]
    pub show_bodies: bool,

    /// Maximum characters retained in body and text previews.
    #[arg(long, value_name = "CHARS", default_value_t = DEFAULT_MAX_PREVIEW)]
    pub max_preview: usize,
}

/// Load `args.cassette` and print the requested inspection view.
pub fn run(args: InspectArgs, color: bool, verbose: bool) -> flightrec_core::Result<()> {
    let cassette = Cassette::load_from_file(&args.cassette)?;
    let options = FormatOptions {
        color,
        verbose,
        max_preview_chars: args.max_preview,
        show_bodies: args.show_bodies,
    };
    let rendered = match args.step {
        Some(index) => format_step(&cassette, index, args.format, &options)?,
        None => format_cassette(&cassette, args.format, &options)?,
    };
    print_output(&rendered);
    Ok(())
}

fn print_output(rendered: &str) {
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
}

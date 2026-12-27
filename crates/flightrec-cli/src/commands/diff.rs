//! `flightrec diff` — compare two cassettes and apply CI regression gates.

use std::fs;
use std::path::{Path, PathBuf};

use clap::Args;
use flightrec_core::diff::{diff_cassettes, DiffThresholds, Regression, RegressionSeverity};
use flightrec_core::format::{format_diff, FormatOptions, OutputFormat};
use flightrec_core::{Cassette, FlightrecError, TrajectoryDiff};

/// Arguments for `flightrec diff`.
#[derive(Debug, Args)]
pub struct DiffArgs {
    /// Baseline cassette JSON file.
    pub baseline: PathBuf,

    /// Candidate cassette JSON file.
    pub candidate: PathBuf,

    /// Output encoding.
    #[arg(long, value_name = "FORMAT", default_value = "terminal")]
    pub format: OutputFormat,

    /// Write the rendered diff report to this file.
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Maximum allowed percentage cost increase.
    #[arg(long, value_name = "FLOAT")]
    pub max_cost_delta_pct: Option<f64>,

    /// Maximum allowed candidate total cost in USD.
    #[arg(long, value_name = "FLOAT")]
    pub max_cost_usd: Option<f64>,

    /// Maximum allowed candidate step count.
    #[arg(long, value_name = "USIZE")]
    pub max_steps: Option<usize>,

    /// Maximum allowed percentage latency increase.
    #[arg(long, value_name = "FLOAT")]
    pub max_latency_delta_pct: Option<f64>,

    /// Fail if the tool call sequence diverges.
    #[arg(long)]
    pub fail_on_tool_drift: bool,

    /// Fail if any step changed model.
    #[arg(long)]
    pub fail_on_model_change: bool,

    /// Fail if the candidate introduces new HTTP 4xx/5xx errors.
    #[arg(long)]
    pub fail_on_new_errors: bool,

    /// Enable `--fail-on-tool-drift`, `--fail-on-model-change`, and `--fail-on-new-errors`.
    #[arg(long)]
    pub strict: bool,
}

impl DiffArgs {
    fn thresholds(&self) -> DiffThresholds {
        DiffThresholds {
            max_cost_increase_pct: self.max_cost_delta_pct,
            fail_on_tool_drift: self.fail_on_tool_drift || self.strict,
            fail_on_model_change: self.fail_on_model_change || self.strict,
            fail_on_new_errors: self.fail_on_new_errors || self.strict,
            ..DiffThresholds::default()
        }
    }
}

/// Load both cassettes, render the trajectory diff, and return a CI exit code.
///
/// Returns `0` when the diff passes every enabled gate and `1` when a
/// regression is detected. File, parse, and render failures are returned as
/// errors so the caller can exit with `2`.
pub fn run(args: DiffArgs, color: bool, verbose: bool) -> flightrec_core::Result<u8> {
    let baseline = Cassette::load_from_file(&args.baseline)?;
    let candidate = Cassette::load_from_file(&args.candidate)?;
    let mut diff = diff_cassettes(&baseline, &candidate, &args.thresholds());
    apply_cli_gates(&mut diff, &args);

    let rendered = format_diff(&diff, args.format, &format_options(color, verbose))?;
    print_output(&rendered);
    if let Some(path) = &args.output {
        let file_rendered = if color {
            format_diff(&diff, args.format, &format_options(false, verbose))?
        } else {
            rendered
        };
        write_output(path, &file_rendered)?;
    }

    Ok(if diff.passed {
        crate::EXIT_SUCCESS
    } else {
        crate::EXIT_CHECK_FAILED
    })
}

fn format_options(color: bool, verbose: bool) -> FormatOptions {
    FormatOptions {
        color,
        verbose,
        ..FormatOptions::default()
    }
}

fn apply_cli_gates(diff: &mut TrajectoryDiff, args: &DiffArgs) {
    if let Some(limit) = args.max_cost_usd {
        if diff.candidate_cost_usd > limit {
            diff.regressions.push(error_regression(
                "max_cost_usd",
                format!(
                    "candidate cost ${:.6} exceeds limit ${:.6}",
                    diff.candidate_cost_usd, limit
                ),
            ));
        }
    }

    if let Some(limit) = args.max_steps {
        if diff.candidate_steps > limit {
            diff.regressions.push(error_regression(
                "max_steps",
                format!(
                    "candidate steps {} exceeds limit {limit}",
                    diff.candidate_steps
                ),
            ));
        }
    }

    if let Some(limit) = args.max_latency_delta_pct {
        if latency_pct_breached(diff, limit) {
            let pct_text = latency_increase_pct(diff)
                .map(|pct| format!("{pct:.4}%"))
                .unwrap_or_else(|| "undefined (baseline duration is 0)".to_string());
            diff.regressions.push(error_regression(
                "max_latency_delta_pct",
                format!("latency increase {pct_text} exceeds limit {limit:.4}%"),
            ));
        }
    }

    diff.passed = diff
        .regressions
        .iter()
        .all(|regression| regression.severity != RegressionSeverity::Error);
}

fn latency_increase_pct(diff: &TrajectoryDiff) -> Option<f64> {
    if diff.baseline_duration_ms == 0 {
        None
    } else {
        Some((diff.duration_delta_ms as f64 / diff.baseline_duration_ms as f64) * 100.0)
    }
}

fn latency_pct_breached(diff: &TrajectoryDiff, limit: f64) -> bool {
    match latency_increase_pct(diff) {
        Some(pct) => pct > limit,
        None => diff.candidate_duration_ms > 0,
    }
}

fn error_regression(rule: &str, message: String) -> Regression {
    Regression {
        rule: rule.to_string(),
        message,
        severity: RegressionSeverity::Error,
    }
}

fn write_output(path: &Path, rendered: &str) -> flightrec_core::Result<()> {
    let mut contents = rendered.to_string();
    if !contents.ends_with('\n') {
        contents.push('\n');
    }
    fs::write(path, contents).map_err(|source| FlightrecError::io_at(path, source))?;
    Ok(())
}

fn print_output(rendered: &str) {
    print!("{rendered}");
    if !rendered.ends_with('\n') {
        println!();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> DiffArgs {
        DiffArgs {
            baseline: PathBuf::from("baseline.json"),
            candidate: PathBuf::from("candidate.json"),
            format: OutputFormat::Terminal,
            output: None,
            max_cost_delta_pct: None,
            max_cost_usd: None,
            max_steps: None,
            max_latency_delta_pct: None,
            fail_on_tool_drift: false,
            fail_on_model_change: false,
            fail_on_new_errors: false,
            strict: false,
        }
    }

    #[test]
    fn strict_enables_boolean_fail_flags() {
        let mut parsed = args();
        parsed.strict = true;
        let thresholds = parsed.thresholds();
        assert!(thresholds.fail_on_tool_drift);
        assert!(thresholds.fail_on_model_change);
        assert!(thresholds.fail_on_new_errors);
        assert_eq!(thresholds.max_cost_increase_pct, None);
    }

    #[test]
    fn max_cost_delta_pct_maps_to_core_threshold() {
        let mut parsed = args();
        parsed.max_cost_delta_pct = Some(12.5);
        parsed.fail_on_tool_drift = true;
        let thresholds = parsed.thresholds();
        assert_eq!(thresholds.max_cost_increase_pct, Some(12.5));
        assert!(thresholds.fail_on_tool_drift);
        assert!(!thresholds.fail_on_model_change);
    }

    #[test]
    fn extra_cli_gates_mark_diff_failed() {
        let mut diff = TrajectoryDiff {
            baseline_name: "baseline".into(),
            candidate_name: "candidate".into(),
            baseline_steps: 1,
            candidate_steps: 3,
            step_delta: 2,
            baseline_tokens: 0,
            candidate_tokens: 0,
            token_delta: 0,
            baseline_cost_usd: 0.01,
            candidate_cost_usd: 0.05,
            cost_delta_usd: 0.04,
            cost_delta_pct: Some(400.0),
            baseline_duration_ms: 10,
            candidate_duration_ms: 20,
            duration_delta_ms: 10,
            tool_sequence_baseline: Vec::new(),
            tool_sequence_candidate: Vec::new(),
            tool_drift: false,
            models_baseline: Vec::new(),
            models_candidate: Vec::new(),
            model_changed: false,
            new_errors: 0,
            resolved_errors: 0,
            step_diffs: Vec::new(),
            regressions: Vec::new(),
            passed: true,
        };
        let mut parsed = args();
        parsed.max_cost_usd = Some(0.02);
        parsed.max_steps = Some(2);
        parsed.max_latency_delta_pct = Some(50.0);
        apply_cli_gates(&mut diff, &parsed);
        assert!(!diff.passed);
        let rules: Vec<_> = diff
            .regressions
            .iter()
            .map(|item| item.rule.as_str())
            .collect();
        assert_eq!(
            rules,
            vec!["max_cost_usd", "max_steps", "max_latency_delta_pct"]
        );
    }
}

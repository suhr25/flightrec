//! `flightrec replay` — serve a recorded cassette through an offline replay proxy.

use std::net::SocketAddr;
use std::path::PathBuf;

use clap::{Args, ValueEnum};
use flightrec_core::matcher::MatchMode;
use flightrec_core::{Cassette, FlightrecError};
use flightrec_proxy::{ReplayConfig, ReplayProxy, ReplayReport, ReplayTimingMode};

use crate::runner::{exit_code_from_status, run_child_command, EnvInjection};

/// Default bind address when wrapping a child command.
pub const DEFAULT_WRAP_BIND: &str = "127.0.0.1:0";
/// Default bind address when running a standalone replay proxy.
pub const DEFAULT_STANDALONE_BIND: &str = "127.0.0.1:8787";

/// SSE replay timing selected by `--timing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, ValueEnum)]
pub enum TimingMode {
    /// Emit recorded chunks immediately.
    #[default]
    Instant,
    /// Preserve recorded delays between chunks.
    Original,
    /// Scale recorded delays by `--speed`.
    Scaled,
}

/// Arguments for `flightrec replay`.
#[derive(Debug, Args)]
pub struct ReplayArgs {
    /// Cassette JSON file to replay.
    pub cassette: PathBuf,

    /// Matcher mode used to select a recorded interaction.
    #[arg(long, value_name = "MODE", default_value = "fuzzy")]
    pub match_mode: MatchMode,

    /// Timing policy applied when replaying recorded SSE chunks.
    #[arg(long, value_name = "MODE", value_enum, default_value_t = TimingMode::Instant)]
    pub timing: TimingMode,

    /// Scale factor used when `--timing scaled`. `2.0` is twice as fast.
    #[arg(long, value_name = "FACTOR", default_value_t = 1.0)]
    pub speed: f64,

    /// Address the replay proxy should bind.
    ///
    /// Defaults to `127.0.0.1:0` when wrapping a child command, or
    /// `127.0.0.1:8787` in standalone proxy mode.
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<SocketAddr>,

    /// Exit with status 1 if any unmatched requests occurred during replay.
    #[arg(long)]
    pub fail_on_miss: bool,

    /// Shorthand for `--match-mode strict --fail-on-miss`.
    #[arg(long)]
    pub strict: bool,

    /// Child command to wrap. Prefix with `--`.
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

impl ReplayArgs {
    fn bind_addr(&self) -> flightrec_core::Result<SocketAddr> {
        if let Some(bind) = self.bind {
            return Ok(bind);
        }
        let default = if self.command.is_empty() {
            DEFAULT_STANDALONE_BIND
        } else {
            DEFAULT_WRAP_BIND
        };
        default.parse().map_err(|err| {
            FlightrecError::invalid_config(format!("invalid default bind address {default}: {err}"))
        })
    }

    fn wrapping_child(&self) -> bool {
        !self.command.is_empty()
    }

    fn match_mode(&self) -> MatchMode {
        if self.strict {
            MatchMode::Strict
        } else {
            self.match_mode
        }
    }

    fn fail_on_miss(&self) -> bool {
        self.fail_on_miss || self.strict
    }
}

/// Start an offline replay proxy, optionally wrap a child command, and report the result.
pub fn run(args: ReplayArgs) -> flightrec_core::Result<u8> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(FlightrecError::io)?;
    runtime.block_on(run_async(args))
}

async fn run_async(args: ReplayArgs) -> flightrec_core::Result<u8> {
    let bind_addr = args.bind_addr()?;
    let wrapping_child = args.wrapping_child();
    let fail_on_miss = args.fail_on_miss();
    let cassette = Cassette::load_from_file(&args.cassette)?;

    let mut config = ReplayConfig::new(bind_addr, cassette);
    config.match_mode = args.match_mode();
    config.timing = replay_timing_from_cli(args.timing, args.speed)?;
    config.fail_on_unmatched = fail_on_miss;

    let handle = ReplayProxy::start(config).await?;
    let local_addr = handle.local_addr();

    if wrapping_child {
        let status = match run_child_command(&args.command, local_addr, &[]).await {
            Ok(status) => status,
            Err(err) => {
                let _ = handle.shutdown().await;
                return Err(err);
            }
        };
        let report = handle.shutdown().await?;
        print_summary(&report);
        Ok(replay_exit_code(
            exit_code_from_status(status),
            fail_on_miss,
            report.unmatched_count,
        ))
    } else {
        print_standalone_hints(local_addr);
        tokio::signal::ctrl_c().await.map_err(FlightrecError::io)?;
        let report = handle.shutdown().await?;
        print_summary(&report);
        Ok(replay_exit_code(
            crate::EXIT_SUCCESS,
            fail_on_miss,
            report.unmatched_count,
        ))
    }
}

pub(crate) fn replay_timing_from_cli(
    timing: TimingMode,
    speed: f64,
) -> flightrec_core::Result<ReplayTimingMode> {
    match timing {
        TimingMode::Instant => Ok(ReplayTimingMode::Instant),
        TimingMode::Original => Ok(ReplayTimingMode::Original),
        TimingMode::Scaled => {
            if !speed.is_finite() || speed <= 0.0 {
                return Err(FlightrecError::invalid_config(format!(
                    "--speed must be a finite number greater than 0, got {speed}"
                )));
            }
            Ok(ReplayTimingMode::Scaled(speed))
        }
    }
}

fn replay_exit_code(child_or_success: u8, fail_on_miss: bool, unmatched_count: usize) -> u8 {
    if fail_on_miss && unmatched_count > 0 {
        crate::EXIT_CHECK_FAILED
    } else {
        child_or_success
    }
}

fn print_standalone_hints(local_addr: SocketAddr) {
    let injection = EnvInjection::new(local_addr);
    eprintln!("flightrec replay proxy listening on {local_addr}");
    for (key, value) in injection.vars() {
        eprintln!("export {key}={value}");
    }
    eprintln!("press Ctrl-C to stop replay");
}

fn print_summary(report: &ReplayReport) {
    let replayed = report.matched_count;
    let unmatched = report.unmatched_count;
    let total = report.total_recorded;
    let replayed_label = if replayed == 1 { "step" } else { "steps" };
    let unmatched_label = if unmatched == 1 { "miss" } else { "misses" };
    let total_label = if total == 1 { "step" } else { "steps" };
    eprintln!(
        "replayed {replayed} {replayed_label}, {unmatched} unmatched {unmatched_label}, {total} total {total_label}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> ReplayArgs {
        ReplayArgs {
            cassette: PathBuf::from("session.cassette.json"),
            match_mode: MatchMode::Fuzzy,
            timing: TimingMode::Instant,
            speed: 1.0,
            bind: None,
            fail_on_miss: false,
            strict: false,
            command: Vec::new(),
        }
    }

    #[test]
    fn bind_defaults_depend_on_child_command() {
        assert_eq!(
            args().bind_addr().unwrap(),
            DEFAULT_STANDALONE_BIND.parse().unwrap()
        );
        let mut wrapped = args();
        wrapped.command = vec!["true".into()];
        assert_eq!(
            wrapped.bind_addr().unwrap(),
            DEFAULT_WRAP_BIND.parse().unwrap()
        );
        wrapped.bind = Some("127.0.0.1:9000".parse().unwrap());
        assert_eq!(
            wrapped.bind_addr().unwrap(),
            "127.0.0.1:9000".parse().unwrap()
        );
    }

    #[test]
    fn strict_enables_strict_matching_and_fail_on_miss() {
        let mut parsed = args();
        parsed.strict = true;
        parsed.match_mode = MatchMode::Sequential;
        parsed.fail_on_miss = false;
        assert_eq!(parsed.match_mode(), MatchMode::Strict);
        assert!(parsed.fail_on_miss());
    }

    #[test]
    fn scaled_timing_rejects_non_positive_speed() {
        let err = replay_timing_from_cli(TimingMode::Scaled, 0.0).unwrap_err();
        assert!(err.to_string().contains("--speed"));
        assert_eq!(
            replay_timing_from_cli(TimingMode::Scaled, 2.0).unwrap(),
            ReplayTimingMode::Scaled(2.0)
        );
        assert_eq!(
            replay_timing_from_cli(TimingMode::Instant, 0.0).unwrap(),
            ReplayTimingMode::Instant
        );
    }

    #[test]
    fn fail_on_miss_overrides_child_exit_code() {
        assert_eq!(replay_exit_code(0, true, 1), crate::EXIT_CHECK_FAILED);
        assert_eq!(replay_exit_code(7, true, 1), crate::EXIT_CHECK_FAILED);
        assert_eq!(replay_exit_code(7, true, 0), 7);
        assert_eq!(replay_exit_code(0, false, 2), 0);
    }
}

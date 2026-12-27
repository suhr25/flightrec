//! `flightrec record` — capture live LLM and MCP traffic into a cassette.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use clap::Args;
use flightrec_core::redact::{RedactionConfig, Redactor};
use flightrec_core::{Cassette, FlightrecError};
use flightrec_proxy::{RecordConfig, RecordProxy, UpstreamRouter};

use crate::runner::{exit_code_from_status, run_child_command, EnvInjection};

/// Default bind address when wrapping a child command.
pub const DEFAULT_WRAP_BIND: &str = "127.0.0.1:0";
/// Default bind address when running a standalone recording proxy.
pub const DEFAULT_STANDALONE_BIND: &str = "127.0.0.1:8787";

/// Arguments for `flightrec record`.
#[derive(Debug, Args)]
pub struct RecordArgs {
    /// Path to save the recorded cassette JSON.
    #[arg(short, long, value_name = "FILE")]
    pub output: PathBuf,

    /// Cassette name stored in metadata. Defaults to the output file stem.
    #[arg(long, value_name = "NAME")]
    pub name: Option<String>,

    /// Address the recording proxy should bind.
    ///
    /// Defaults to `127.0.0.1:0` when wrapping a child command, or
    /// `127.0.0.1:8787` in standalone proxy mode.
    #[arg(long, value_name = "ADDR")]
    pub bind: Option<SocketAddr>,

    /// Override the default OpenAI upstream origin.
    #[arg(long, value_name = "URL")]
    pub openai_upstream: Option<String>,

    /// Override the default Anthropic upstream origin.
    #[arg(long, value_name = "URL")]
    pub anthropic_upstream: Option<String>,

    /// Override the default Gemini upstream origin.
    #[arg(long, value_name = "URL")]
    pub gemini_upstream: Option<String>,

    /// MCP upstream origin. `/mcp` has no public default.
    #[arg(long, value_name = "URL")]
    pub mcp_upstream: Option<String>,

    /// Fallback upstream used when no prefix matches.
    #[arg(long, value_name = "URL")]
    pub default_upstream: Option<String>,

    /// Disable default secret redaction.
    #[arg(long)]
    pub no_redact: bool,

    /// Extra header names to redact. Repeat to add more than one.
    #[arg(long = "redact-header", value_name = "HEADER")]
    pub redact_header: Vec<String>,

    /// Child command to wrap. Prefix with `--`.
    #[arg(last = true, value_name = "COMMAND")]
    pub command: Vec<String>,
}

impl RecordArgs {
    fn cassette_name(&self) -> String {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            return name.to_string();
        }
        self.output
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::trim)
            .filter(|stem| !stem.is_empty())
            .unwrap_or("flightrec-record")
            .to_string()
    }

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
}

/// Start a recording proxy, optionally wrap a child command, and save the cassette.
pub fn run(args: RecordArgs) -> flightrec_core::Result<u8> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(FlightrecError::io)?;
    runtime.block_on(run_async(args))
}

async fn run_async(args: RecordArgs) -> flightrec_core::Result<u8> {
    let bind_addr = args.bind_addr()?;
    let cassette_name = args.cassette_name();
    let wrapping_child = args.wrapping_child();

    let mut config = RecordConfig::new(bind_addr, cassette_name);
    config.router = build_router(&args);
    config.redactor = build_redactor(&args);
    config.output_path = None;

    let handle = RecordProxy::start(config).await?;
    let local_addr = handle.local_addr();

    if wrapping_child {
        let status = match run_child_command(&args.command, local_addr, &[]).await {
            Ok(status) => status,
            Err(err) => {
                let _ = handle.shutdown().await;
                return Err(err);
            }
        };
        let cassette = finalize_cassette(handle, &args).await?;
        print_summary(&cassette, &args.output);
        Ok(exit_code_from_status(status))
    } else {
        print_standalone_hints(local_addr);
        tokio::signal::ctrl_c().await.map_err(FlightrecError::io)?;
        let cassette = finalize_cassette(handle, &args).await?;
        print_summary(&cassette, &args.output);
        Ok(crate::EXIT_SUCCESS)
    }
}

async fn finalize_cassette(
    handle: flightrec_proxy::ProxyHandle,
    args: &RecordArgs,
) -> flightrec_core::Result<Cassette> {
    let mut cassette = handle.shutdown().await?;
    cassette.metadata.command = recorded_command(args);
    save_cassette(&cassette, &args.output)?;
    Ok(cassette)
}

fn recorded_command(args: &RecordArgs) -> Vec<String> {
    let mut command = vec!["flightrec".to_string(), "record".to_string()];
    command.extend(args.command.iter().cloned());
    command
}

fn save_cassette(cassette: &Cassette, path: &Path) -> flightrec_core::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|source| FlightrecError::io_at(parent, source))?;
        }
    }
    cassette.save_to_path(path)
}

fn build_router(args: &RecordArgs) -> UpstreamRouter {
    let mut router = UpstreamRouter::with_defaults();
    if let Some(upstream) = &args.openai_upstream {
        router.insert("/openai", upstream);
    }
    if let Some(upstream) = &args.anthropic_upstream {
        router.insert("/anthropic", upstream);
    }
    if let Some(upstream) = &args.gemini_upstream {
        router.insert("/gemini", upstream);
    }
    if let Some(upstream) = &args.mcp_upstream {
        router.insert("/mcp", upstream);
    }
    if let Some(upstream) = &args.default_upstream {
        router.default_upstream = Some(upstream.clone());
    }
    router
}

fn build_redactor(args: &RecordArgs) -> Redactor {
    if args.no_redact {
        return Redactor::disabled();
    }
    let mut config = RedactionConfig::default();
    for header in &args.redact_header {
        config.add_header(header);
    }
    Redactor::new(config)
}

fn print_standalone_hints(local_addr: SocketAddr) {
    let injection = EnvInjection::new(local_addr);
    eprintln!("flightrec record proxy listening on {local_addr}");
    for (key, value) in injection.vars() {
        eprintln!("export {key}={value}");
    }
    eprintln!("press Ctrl-C to stop recording and save the cassette");
}

fn print_summary(cassette: &Cassette, output: &Path) {
    let summary = &cassette.metadata.summary;
    let steps = summary.total_interactions;
    let tokens = summary.total_tokens.total_tokens;
    let cost = summary
        .estimated_cost_usd
        .map(|value| format!("${value:.6}"))
        .unwrap_or_else(|| "n/a".to_string());
    let step_label = if steps == 1 { "step" } else { "steps" };
    eprintln!(
        "recorded {steps} {step_label}, {tokens} tokens, cost {cost}, saved to {}",
        output.display()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> RecordArgs {
        RecordArgs {
            output: PathBuf::from("session.cassette.json"),
            name: None,
            bind: None,
            openai_upstream: None,
            anthropic_upstream: None,
            gemini_upstream: None,
            mcp_upstream: None,
            default_upstream: None,
            no_redact: false,
            redact_header: Vec::new(),
            command: Vec::new(),
        }
    }

    #[test]
    fn cassette_name_defaults_to_output_stem() {
        assert_eq!(args().cassette_name(), "session.cassette");
        let mut named = args();
        named.name = Some("demo-run".into());
        assert_eq!(named.cassette_name(), "demo-run");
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
    fn router_applies_upstream_overrides() {
        let mut parsed = args();
        parsed.openai_upstream = Some("http://127.0.0.1:9".into());
        parsed.mcp_upstream = Some("http://127.0.0.1:10".into());
        parsed.default_upstream = Some("http://127.0.0.1:11".into());
        let router = build_router(&parsed);
        let openai = router
            .resolve("/openai/v1/chat/completions", None, None)
            .unwrap();
        assert_eq!(openai.url, "http://127.0.0.1:9/v1/chat/completions");
        let mcp = router.resolve("/mcp", None, None).unwrap();
        assert_eq!(mcp.url, "http://127.0.0.1:10/");
        let fallback = router.resolve("/health", None, None).unwrap();
        assert_eq!(fallback.url, "http://127.0.0.1:11/health");
    }
}

//! Reusable child-process runner for `record`, `replay`, and `fork`.

use std::net::SocketAddr;
use std::process::{ExitStatus, Stdio};

use flightrec_core::{FlightrecError, Result};
use tokio::process::Command;

/// Environment variable that points clients at the local flightrec proxy.
pub const FLIGHTREC_PROXY_URL: &str = "FLIGHTREC_PROXY_URL";
/// OpenAI SDK base URL redirected through the local proxy.
pub const OPENAI_BASE_URL: &str = "OPENAI_BASE_URL";
/// Anthropic SDK base URL redirected through the local proxy.
pub const ANTHROPIC_BASE_URL: &str = "ANTHROPIC_BASE_URL";
/// Gemini SDK base URL redirected through the local proxy.
pub const GEMINI_BASE_URL: &str = "GEMINI_BASE_URL";
/// MCP client base URL redirected through the local proxy.
pub const MCP_SERVER_URL: &str = "MCP_SERVER_URL";

/// Builds environment variables that point standard LLM and MCP SDKs at a local proxy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnvInjection {
    proxy_addr: SocketAddr,
}

impl EnvInjection {
    /// Create an injector for `proxy_addr`. Clients are always pointed at `127.0.0.1`.
    pub fn new(proxy_addr: SocketAddr) -> Self {
        Self { proxy_addr }
    }

    /// Local proxy origin, always `http://127.0.0.1:<port>`.
    pub fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.proxy_addr.port())
    }

    /// Environment pairs injected into a wrapped child process.
    pub fn vars(&self) -> Vec<(String, String)> {
        let proxy_url = self.proxy_url();
        vec![
            (FLIGHTREC_PROXY_URL.to_string(), proxy_url.clone()),
            (
                OPENAI_BASE_URL.to_string(),
                format!("{proxy_url}/openai/v1"),
            ),
            (
                ANTHROPIC_BASE_URL.to_string(),
                format!("{proxy_url}/anthropic"),
            ),
            (GEMINI_BASE_URL.to_string(), format!("{proxy_url}/gemini")),
            (MCP_SERVER_URL.to_string(), format!("{proxy_url}/mcp")),
        ]
    }

    /// Apply the proxy environment variables to `command`.
    pub fn apply(&self, command: &mut Command) {
        for (key, value) in self.vars() {
            command.env(key, value);
        }
    }
}

/// Run `command` with inherited stdio and proxy environment variables.
///
/// `extra_env` is applied after the proxy variables so callers can override them.
pub async fn run_child_command(
    command: &[String],
    proxy_addr: SocketAddr,
    extra_env: &[(String, String)],
) -> Result<ExitStatus> {
    let Some((program, args)) = command.split_first() else {
        return Err(FlightrecError::invalid_config(
            "child command must not be empty",
        ));
    };
    if program.trim().is_empty() {
        return Err(FlightrecError::invalid_config(
            "child command program must not be empty",
        ));
    }

    let mut child = Command::new(program);
    child
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    EnvInjection::new(proxy_addr).apply(&mut child);
    for (key, value) in extra_env {
        child.env(key, value);
    }

    child.status().await.map_err(|source| {
        FlightrecError::invalid_config(format!("failed to run child command `{program}`: {source}"))
    })
}

/// Convert a child [`ExitStatus`] into a process exit code.
pub fn exit_code_from_status(status: ExitStatus) -> u8 {
    if let Some(code) = status.code() {
        return u8::try_from(code).unwrap_or(u8::MAX);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return u8::try_from(128 + signal).unwrap_or(1);
        }
    }
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_injection_points_sdks_at_local_proxy() {
        let injection = EnvInjection::new("127.0.0.1:18787".parse().unwrap());
        let vars = injection.vars();
        assert_eq!(
            vars,
            vec![
                (
                    "FLIGHTREC_PROXY_URL".to_string(),
                    "http://127.0.0.1:18787".to_string()
                ),
                (
                    "OPENAI_BASE_URL".to_string(),
                    "http://127.0.0.1:18787/openai/v1".to_string()
                ),
                (
                    "ANTHROPIC_BASE_URL".to_string(),
                    "http://127.0.0.1:18787/anthropic".to_string()
                ),
                (
                    "GEMINI_BASE_URL".to_string(),
                    "http://127.0.0.1:18787/gemini".to_string()
                ),
                (
                    "MCP_SERVER_URL".to_string(),
                    "http://127.0.0.1:18787/mcp".to_string()
                ),
            ]
        );
    }

    #[test]
    fn env_injection_uses_loopback_even_for_unspecified_bind() {
        let injection = EnvInjection::new("0.0.0.0:9999".parse().unwrap());
        assert_eq!(injection.proxy_url(), "http://127.0.0.1:9999");
    }

    #[tokio::test]
    async fn run_child_command_returns_exit_status() {
        let status = run_child_command(
            &["sh".into(), "-c".into(), "exit 7".into()],
            "127.0.0.1:9".parse().unwrap(),
            &[],
        )
        .await
        .expect("run child");
        assert_eq!(status.code(), Some(7));
        assert_eq!(exit_code_from_status(status), 7);
    }

    #[tokio::test]
    async fn run_child_command_rejects_empty_command() {
        let err = run_child_command(&[], "127.0.0.1:9".parse().unwrap(), &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("must not be empty"));
    }
}

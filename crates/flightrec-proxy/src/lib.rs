//! HTTP/SSE and MCP proxy for recording and offline replay.

// Replay diagnostics keep several owned strings on `FlightrecError`, which
// exceeds clippy's default size threshold for `Result`.
#![allow(clippy::result_large_err)]

mod record;
mod router;

pub use record::{ProxyHandle, RecordConfig, RecordProxy};
pub use router::{
    ResolvedUpstream, UpstreamRoute, UpstreamRouter, DEFAULT_ANTHROPIC_UPSTREAM,
    DEFAULT_GEMINI_UPSTREAM, DEFAULT_OPENAI_UPSTREAM, UPSTREAM_OVERRIDE_HEADER,
};

/// Returns the core crate version used by the proxy.
pub fn core_version() -> &'static str {
    flightrec_core::version()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn depends_on_core() {
        assert_eq!(core_version(), flightrec_core::version());
    }
}

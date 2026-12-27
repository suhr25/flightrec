//! HTTP/SSE and MCP proxy for recording and offline replay.

// Replay diagnostics keep several owned strings on `FlightrecError`, which
// exceeds clippy's default size threshold for `Result`.
#![allow(clippy::result_large_err)]

mod fork;
mod record;
mod replay;
mod router;
mod sse;

pub use fork::{ForkConfig, ForkHandle, ForkProxy, ForkResult};
pub use record::{ProxyHandle, RecordConfig, RecordProxy};
pub use replay::{ReplayConfig, ReplayHandle, ReplayProxy, ReplayReport, UnmatchedReplayRequest};
pub use router::{
    ResolvedUpstream, UpstreamRoute, UpstreamRouter, DEFAULT_ANTHROPIC_UPSTREAM,
    DEFAULT_GEMINI_UPSTREAM, DEFAULT_OPENAI_UPSTREAM, UPSTREAM_OVERRIDE_HEADER,
};
pub use sse::{
    encode_sse_chunk, is_sse_content_type, replay_delay, sse_response_stream,
    sse_response_stream_with_status, ReplayTimingMode,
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

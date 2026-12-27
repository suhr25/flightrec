//! Core types and recording primitives for flightrec.

// Replay diagnostics keep several owned strings on `FlightrecError`, which
// exceeds clippy's default size threshold for `Result`.
#![allow(clippy::result_large_err)]

pub mod cassette;
pub mod diff;
pub mod error;
pub mod parsers;
pub mod pricing;
pub mod redact;

pub use cassette::{
    BodyPayload, Cassette, CassetteMetadata, CassetteSummary, Interaction, LlmStep, McpStep,
    Provider, RecordedRequest, RecordedResponse, SemanticStep, SseChunk, ToolCall,
    CASSETTE_SCHEMA_VERSION,
};
pub use diff::{
    diff_cassettes, DiffThresholds, Regression, RegressionSeverity, StepChangeKind, StepDiff,
    TrajectoryDiff,
};
pub use error::{FlightrecError, Result};
pub use parsers::{ParserRegistry, ProtocolParser};

/// Returns the crate version declared in `Cargo.toml`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_matches_package() {
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
        assert!(!version().is_empty());
    }

    #[test]
    fn reexports_error_types() {
        let err = FlightrecError::invalid_config("missing cassette directory");
        let result: Result<()> = Err(err);
        assert!(result.is_err());
    }

    #[test]
    fn reexports_cassette_and_parser_types() {
        let cassette = Cassette::new("reexport", vec!["flightrec".into()]);
        assert_eq!(cassette.schema_version, CASSETTE_SCHEMA_VERSION);
        let registry = ParserRegistry::new();
        let request = RecordedRequest {
            method: "GET".into(),
            url: "https://example.test/health".into(),
            path: "/health".into(),
            headers: Default::default(),
            body: BodyPayload::Empty,
        };
        let response = RecordedResponse {
            status: 200,
            headers: Default::default(),
            body: BodyPayload::Empty,
            sse_events: None,
        };
        let (provider, semantic) = registry.parse(&request, &response);
        assert_eq!(provider, Provider::Unknown);
        assert!(semantic.is_none());
    }

    #[test]
    fn reexports_diff_types() {
        let baseline = Cassette::new("baseline", vec!["flightrec".into()]);
        let candidate = Cassette::new("candidate", vec!["flightrec".into()]);
        let diff = diff_cassettes(&baseline, &candidate, &DiffThresholds::default());
        assert!(diff.passed);
        assert_eq!(diff.step_delta, 0);
        assert!(diff.step_diffs.is_empty());
    }
}

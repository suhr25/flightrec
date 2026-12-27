//! Structured error types and diagnostic formatting for flightrec.

use std::path::{Path, PathBuf};

/// Convenient result alias used throughout flightrec.
pub type Result<T> = std::result::Result<T, FlightrecError>;

/// Errors produced while recording, loading, or replaying cassettes.
#[derive(Debug, thiserror::Error)]
pub enum FlightrecError {
    /// Filesystem or other I/O failure, optionally tied to a path.
    #[error("{}", format_io(path.as_deref(), source))]
    Io {
        /// Path involved in the failure, when known.
        path: Option<PathBuf>,
        /// Underlying I/O error.
        #[source]
        source: std::io::Error,
    },

    /// JSON serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    /// Cassette contents are missing required fields or otherwise unusable.
    #[error("invalid cassette: {0}")]
    InvalidCassette(String),

    /// Cassette schema version is newer or otherwise unsupported.
    #[error(
        "unsupported cassette schema version {found}; this build supports version {supported}. Upgrade flightrec or re-record the cassette with a compatible version"
    )]
    UnsupportedSchemaVersion {
        /// Schema version found in the cassette.
        found: u32,
        /// Schema version supported by this build.
        supported: u32,
    },

    /// A live request did not match the next recorded interaction.
    #[error("{}", format_replay_mismatch(step, method, path, expected_summary, actual_summary, hint.as_deref()))]
    ReplayMismatch {
        /// Zero-based index of the interaction being replayed.
        step: usize,
        /// HTTP method of the live request.
        method: String,
        /// Path of the live request.
        path: String,
        /// Summary of the recorded request that was expected.
        expected_summary: String,
        /// Summary of the live request that was observed.
        actual_summary: String,
        /// Optional extra guidance for resolving the mismatch.
        hint: Option<String>,
    },

    /// Replay received a request after every recorded interaction was consumed.
    #[error("{}", format_cassette_exhausted(*step, method, path))]
    CassetteExhausted {
        /// Zero-based index of the unexpected request.
        step: usize,
        /// HTTP method of the unexpected request.
        method: String,
        /// Path of the unexpected request.
        path: String,
    },

    /// Provider-specific protocol payload could not be parsed.
    #[error("failed to parse {provider} protocol: {message}")]
    ProtocolParse {
        /// Provider or protocol name, such as `openai` or `mcp`.
        provider: String,
        /// Parse failure details.
        message: String,
    },

    /// Runtime or CLI configuration is invalid.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}

impl FlightrecError {
    /// Builds an I/O error with no associated path.
    pub fn io(source: std::io::Error) -> Self {
        Self::Io { path: None, source }
    }

    /// Builds an I/O error associated with `path`.
    pub fn io_at(path: impl Into<PathBuf>, source: std::io::Error) -> Self {
        Self::Io {
            path: Some(path.into()),
            source,
        }
    }

    /// Builds an invalid-cassette error.
    pub fn invalid_cassette(message: impl Into<String>) -> Self {
        Self::InvalidCassette(message.into())
    }

    /// Builds an unsupported-schema-version error.
    pub fn unsupported_schema_version(found: u32, supported: u32) -> Self {
        Self::UnsupportedSchemaVersion { found, supported }
    }

    /// Builds a replay-mismatch error without an extra hint.
    pub fn replay_mismatch(
        step: usize,
        method: impl Into<String>,
        path: impl Into<String>,
        expected_summary: impl Into<String>,
        actual_summary: impl Into<String>,
    ) -> Self {
        Self::ReplayMismatch {
            step,
            method: method.into(),
            path: path.into(),
            expected_summary: expected_summary.into(),
            actual_summary: actual_summary.into(),
            hint: None,
        }
    }

    /// Builds a replay-mismatch error with an actionable hint.
    pub fn replay_mismatch_with_hint(
        step: usize,
        method: impl Into<String>,
        path: impl Into<String>,
        expected_summary: impl Into<String>,
        actual_summary: impl Into<String>,
        hint: impl Into<String>,
    ) -> Self {
        Self::ReplayMismatch {
            step,
            method: method.into(),
            path: path.into(),
            expected_summary: expected_summary.into(),
            actual_summary: actual_summary.into(),
            hint: Some(hint.into()),
        }
    }

    /// Builds a cassette-exhausted error.
    pub fn cassette_exhausted(
        step: usize,
        method: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self::CassetteExhausted {
            step,
            method: method.into(),
            path: path.into(),
        }
    }

    /// Builds a protocol-parse error.
    pub fn protocol_parse(provider: impl Into<String>, message: impl Into<String>) -> Self {
        Self::ProtocolParse {
            provider: provider.into(),
            message: message.into(),
        }
    }

    /// Builds an invalid-configuration error.
    pub fn invalid_config(message: impl Into<String>) -> Self {
        Self::InvalidConfig(message.into())
    }

    /// Returns the I/O path associated with this error, if any.
    pub fn io_path(&self) -> Option<&Path> {
        match self {
            Self::Io { path, .. } => path.as_deref(),
            _ => None,
        }
    }
}

impl From<std::io::Error> for FlightrecError {
    fn from(source: std::io::Error) -> Self {
        Self::io(source)
    }
}

fn format_io(path: Option<&Path>, source: &std::io::Error) -> String {
    match path {
        Some(path) => format!("I/O error at {}: {source}", path.display()),
        None => format!("I/O error: {source}"),
    }
}

fn format_replay_mismatch(
    step: &usize,
    method: &str,
    path: &str,
    expected_summary: &str,
    actual_summary: &str,
    hint: Option<&str>,
) -> String {
    let mut message = format!(
        "replay mismatch at step {step} for {method} {path}\n  expected: {expected_summary}\n  actual:   {actual_summary}"
    );
    match hint {
        Some(hint) if !hint.is_empty() => {
            message.push_str("\n  hint: ");
            message.push_str(hint);
        }
        _ => {
            message.push_str(
                "\n  hint: compare the live request with the recorded interaction; re-record the cassette if the client contract changed",
            );
        }
    }
    message
}

fn format_cassette_exhausted(step: usize, method: &str, path: &str) -> String {
    format!(
        "cassette exhausted at step {step}: received {method} {path} after all recorded interactions were consumed\n  hint: re-record the cassette, or check that the client is not issuing extra requests compared with the original recording"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error;
    use std::io::{Error as IoError, ErrorKind};

    fn sample_io() -> IoError {
        IoError::new(ErrorKind::NotFound, "cassette file missing")
    }

    fn sample_json_error() -> serde_json::Error {
        serde_json::from_str::<serde_json::Value>("{not json").unwrap_err()
    }

    #[test]
    fn io_without_path_formats_source() {
        let err = FlightrecError::io(sample_io());
        assert_eq!(err.to_string(), "I/O error: cassette file missing");
        assert!(err.io_path().is_none());
        assert_eq!(
            err.source().map(ToString::to_string).as_deref(),
            Some("cassette file missing")
        );
    }

    #[test]
    fn io_with_path_includes_path_in_message() {
        let err = FlightrecError::io_at("cassettes/chat.json", sample_io());
        assert_eq!(
            err.to_string(),
            "I/O error at cassettes/chat.json: cassette file missing"
        );
        assert_eq!(err.io_path(), Some(Path::new("cassettes/chat.json")));
    }

    #[test]
    fn io_converts_from_std_io_error() {
        let err: FlightrecError = sample_io().into();
        match err {
            FlightrecError::Io { path, source } => {
                assert!(path.is_none());
                assert_eq!(source.kind(), ErrorKind::NotFound);
            }
            other => panic!("expected Io, got {other:?}"),
        }
    }

    #[test]
    fn serialization_formats_and_converts() {
        let json_err = sample_json_error();
        let json_message = json_err.to_string();
        let err = FlightrecError::from(json_err);
        assert_eq!(
            err.to_string(),
            format!("serialization error: {json_message}")
        );
        assert!(err.source().is_some());
        assert!(matches!(err, FlightrecError::Serialization(_)));
    }

    #[test]
    fn invalid_cassette_includes_reason() {
        let err = FlightrecError::invalid_cassette("missing interactions array");
        assert_eq!(
            err.to_string(),
            "invalid cassette: missing interactions array"
        );
    }

    #[test]
    fn unsupported_schema_version_is_actionable() {
        let err = FlightrecError::unsupported_schema_version(3, 1);
        let message = err.to_string();
        assert!(message.contains("unsupported cassette schema version 3"));
        assert!(message.contains("this build supports version 1"));
        assert!(message.contains("Upgrade flightrec or re-record the cassette"));
    }

    #[test]
    fn replay_mismatch_without_hint_uses_default_diagnostic() {
        let err = FlightrecError::replay_mismatch(
            2,
            "POST",
            "/v1/chat/completions",
            "POST /v1/chat/completions body={\"model\":\"gpt-4\"}",
            "POST /v1/chat/completions body={\"model\":\"gpt-4o\"}",
        );
        let message = err.to_string();
        assert!(message.starts_with("replay mismatch at step 2 for POST /v1/chat/completions"));
        assert!(message.contains("expected: POST /v1/chat/completions body={\"model\":\"gpt-4\"}"));
        assert!(message.contains("actual:   POST /v1/chat/completions body={\"model\":\"gpt-4o\"}"));
        assert!(message.contains(
            "hint: compare the live request with the recorded interaction; re-record the cassette if the client contract changed"
        ));
    }

    #[test]
    fn replay_mismatch_with_hint_includes_custom_diagnostic() {
        let err = FlightrecError::replay_mismatch_with_hint(
            0,
            "GET",
            "/v1/models",
            "GET /v1/models",
            "GET /v1/models?limit=10",
            "query strings are part of the recorded request key",
        );
        let message = err.to_string();
        assert!(message.contains("replay mismatch at step 0 for GET /v1/models"));
        assert!(message.contains("hint: query strings are part of the recorded request key"));
        assert!(!message.contains("compare the live request with the recorded interaction"));
    }

    #[test]
    fn replay_mismatch_empty_hint_falls_back_to_default() {
        let err = FlightrecError::ReplayMismatch {
            step: 1,
            method: "POST".into(),
            path: "/mcp".into(),
            expected_summary: "tools/list".into(),
            actual_summary: "tools/call".into(),
            hint: Some(String::new()),
        };
        assert!(err
            .to_string()
            .contains("hint: compare the live request with the recorded interaction"));
    }

    #[test]
    fn cassette_exhausted_explains_extra_request() {
        let err = FlightrecError::cassette_exhausted(4, "POST", "/v1/embeddings");
        let message = err.to_string();
        assert!(message.starts_with(
            "cassette exhausted at step 4: received POST /v1/embeddings after all recorded interactions were consumed"
        ));
        assert!(message.contains(
            "hint: re-record the cassette, or check that the client is not issuing extra requests compared with the original recording"
        ));
    }

    #[test]
    fn protocol_parse_includes_provider_and_message() {
        let err = FlightrecError::protocol_parse("mcp", "missing jsonrpc field");
        assert_eq!(
            err.to_string(),
            "failed to parse mcp protocol: missing jsonrpc field"
        );
    }

    #[test]
    fn invalid_config_includes_reason() {
        let err = FlightrecError::invalid_config("listen address is empty");
        assert_eq!(
            err.to_string(),
            "invalid configuration: listen address is empty"
        );
    }

    #[test]
    fn result_alias_carries_flightrec_error() {
        fn load() -> Result<()> {
            Err(FlightrecError::invalid_cassette("empty file"))
        }

        let err = load().unwrap_err();
        assert_eq!(err.to_string(), "invalid cassette: empty file");
    }

    #[test]
    fn constructors_accept_owned_and_borrowed_strings() {
        let method = String::from("PUT");
        let path = "/v1/files/abc";
        let err = FlightrecError::cassette_exhausted(1, method, path);
        match err {
            FlightrecError::CassetteExhausted { step, method, path } => {
                assert_eq!(step, 1);
                assert_eq!(method, "PUT");
                assert_eq!(path, "/v1/files/abc");
            }
            other => panic!("expected CassetteExhausted, got {other:?}"),
        }
    }
}

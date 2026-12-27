//! Core types and recording primitives for flightrec.

// Replay diagnostics keep several owned strings on `FlightrecError`, which
// exceeds clippy's default size threshold for `Result`.
#![allow(clippy::result_large_err)]

pub mod error;
pub mod pricing;
pub mod redact;

pub use error::{FlightrecError, Result};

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
}

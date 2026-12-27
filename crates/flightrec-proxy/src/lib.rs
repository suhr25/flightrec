//! HTTP/SSE and MCP proxy for recording and offline replay.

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

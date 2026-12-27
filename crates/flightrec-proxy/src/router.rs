//! Map incoming proxy requests to upstream base URLs.

use std::collections::BTreeMap;

use flightrec_core::{FlightrecError, Result};

/// Header that overrides the resolved upstream base URL for a single request.
pub const UPSTREAM_OVERRIDE_HEADER: &str = "x-flightrec-upstream";

/// Default OpenAI API origin used by [`UpstreamRouter::with_defaults`].
pub const DEFAULT_OPENAI_UPSTREAM: &str = "https://api.openai.com";
/// Default Anthropic API origin used by [`UpstreamRouter::with_defaults`].
pub const DEFAULT_ANTHROPIC_UPSTREAM: &str = "https://api.anthropic.com";
/// Default Gemini API origin used by [`UpstreamRouter::with_defaults`].
pub const DEFAULT_GEMINI_UPSTREAM: &str = "https://generativelanguage.googleapis.com";

/// Named prefix mapped to an upstream base URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamRoute {
    /// Path prefix such as `/openai`. A trailing slash is not required.
    pub prefix: String,
    /// Upstream origin, optionally including a path prefix.
    pub upstream: String,
}

/// Result of resolving an incoming proxy request to an upstream URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedUpstream {
    /// Absolute URL forwarded to the upstream, including the query string.
    pub url: String,
    /// Upstream origin that was selected.
    pub upstream_base: String,
    /// Path forwarded to the upstream after prefix stripping.
    pub forwarded_path: String,
    /// Raw query string without a leading `?`, when present.
    pub query: Option<String>,
    /// Prefix that matched, when routing used a named or custom prefix.
    pub matched_prefix: Option<String>,
}

/// Routes proxy traffic to provider-specific or custom upstreams.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpstreamRouter {
    routes: BTreeMap<String, String>,
    /// Fallback origin used when no prefix matches and no override header is set.
    pub default_upstream: Option<String>,
}

impl UpstreamRouter {
    /// Create an empty router with no prefixes and no default upstream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Router with the built-in `/openai`, `/anthropic`, and `/gemini` prefixes.
    ///
    /// `/mcp` has no public default origin; insert it with [`Self::insert`] or
    /// rely on [`Self::default_upstream`].
    pub fn with_defaults() -> Self {
        let mut router = Self::new();
        router.insert("/openai", DEFAULT_OPENAI_UPSTREAM);
        router.insert("/anthropic", DEFAULT_ANTHROPIC_UPSTREAM);
        router.insert("/gemini", DEFAULT_GEMINI_UPSTREAM);
        router
    }

    /// Build a router from prefix-to-upstream pairs.
    pub fn from_routes<I, P, U>(routes: I) -> Self
    where
        I: IntoIterator<Item = (P, U)>,
        P: Into<String>,
        U: Into<String>,
    {
        let mut router = Self::new();
        for (prefix, upstream) in routes {
            router.insert(prefix, upstream);
        }
        router
    }

    /// Set the fallback upstream used when no prefix matches.
    pub fn with_default_upstream(mut self, upstream: impl Into<String>) -> Self {
        self.default_upstream = Some(upstream.into());
        self
    }

    /// Insert or replace a prefix route. Returns the previous upstream, if any.
    pub fn insert(
        &mut self,
        prefix: impl Into<String>,
        upstream: impl Into<String>,
    ) -> Option<String> {
        self.routes
            .insert(normalize_prefix(&prefix.into()), upstream.into())
    }

    /// Return the configured prefix routes in sorted prefix order.
    pub fn routes(&self) -> Vec<UpstreamRoute> {
        self.routes
            .iter()
            .map(|(prefix, upstream)| UpstreamRoute {
                prefix: prefix.clone(),
                upstream: upstream.clone(),
            })
            .collect()
    }

    /// Resolve `path` and `query` using prefix routes, the default upstream, and
    /// an optional `X-Flightrec-Upstream` override.
    pub fn resolve(
        &self,
        path: &str,
        query: Option<&str>,
        override_upstream: Option<&str>,
    ) -> Result<ResolvedUpstream> {
        let path = normalize_request_path(path);
        let query = query
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned);

        let matched = self.match_prefix(&path);
        let forwarded_path = match &matched {
            Some((prefix, _)) => strip_prefix(&path, prefix),
            None => path.clone(),
        };

        let override_upstream = override_upstream
            .map(str::trim)
            .filter(|value| !value.is_empty());

        let (upstream_base, matched_prefix) = if let Some(override_upstream) = override_upstream {
            (
                override_upstream.to_string(),
                matched.map(|(prefix, _)| prefix),
            )
        } else if let Some((prefix, upstream)) = matched {
            (upstream, Some(prefix))
        } else if let Some(default_upstream) = self
            .default_upstream
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            (default_upstream.to_string(), None)
        } else {
            return Err(FlightrecError::invalid_config(format!(
                "no upstream configured for path {path}"
            )));
        };

        let url = join_upstream(&upstream_base, &forwarded_path, query.as_deref())?;
        Ok(ResolvedUpstream {
            url,
            upstream_base,
            forwarded_path,
            query,
            matched_prefix,
        })
    }

    fn match_prefix(&self, path: &str) -> Option<(String, String)> {
        self.routes
            .iter()
            .filter(|(prefix, _)| prefix_matches(path, prefix))
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(prefix, upstream)| (prefix.clone(), upstream.clone()))
    }
}

fn normalize_prefix(prefix: &str) -> String {
    let trimmed = prefix.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".to_string();
    }
    let with_slash = if trimmed.starts_with('/') {
        trimmed.to_string()
    } else {
        format!("/{trimmed}")
    };
    with_slash.trim_end_matches('/').to_string()
}

fn normalize_request_path(path: &str) -> String {
    if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn prefix_matches(path: &str, prefix: &str) -> bool {
    if prefix == "/" {
        return true;
    }
    path == prefix || path.starts_with(&format!("{prefix}/"))
}

fn strip_prefix(path: &str, prefix: &str) -> String {
    if prefix == "/" {
        return path.to_string();
    }
    if path == prefix {
        return "/".to_string();
    }
    let rest = path.strip_prefix(prefix).unwrap_or(path);
    if rest.is_empty() {
        "/".to_string()
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        format!("/{rest}")
    }
}

fn join_upstream(base: &str, path: &str, query: Option<&str>) -> Result<String> {
    let base = base.trim();
    if base.is_empty() {
        return Err(FlightrecError::invalid_config("upstream URL is empty"));
    }
    if !(base.starts_with("http://") || base.starts_with("https://")) {
        return Err(FlightrecError::invalid_config(format!(
            "upstream URL must start with http:// or https://, got {base}"
        )));
    }

    let base = base.trim_end_matches('/');
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    let mut url = format!("{base}{path}");
    if let Some(query) = query.filter(|value| !value.is_empty()) {
        url.push('?');
        url.push_str(query);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router() -> UpstreamRouter {
        let mut router = UpstreamRouter::with_defaults();
        router.insert("/openai", "http://127.0.0.1:9");
        router.insert("/anthropic", "http://127.0.0.1:10");
        router.insert("/gemini", "http://127.0.0.1:11");
        router.insert("/mcp", "http://127.0.0.1:12");
        router.default_upstream = Some("http://127.0.0.1:13".into());
        router
    }

    #[test]
    fn strips_named_prefixes_and_preserves_query() {
        let resolved = router()
            .resolve("/openai/v1/chat/completions", Some("foo=1&bar=two"), None)
            .unwrap();
        assert_eq!(resolved.forwarded_path, "/v1/chat/completions");
        assert_eq!(resolved.query.as_deref(), Some("foo=1&bar=two"));
        assert_eq!(
            resolved.url,
            "http://127.0.0.1:9/v1/chat/completions?foo=1&bar=two"
        );
        assert_eq!(resolved.matched_prefix.as_deref(), Some("/openai"));
    }

    #[test]
    fn routes_anthropic_gemini_and_mcp_prefixes() {
        let anthropic = router()
            .resolve("/anthropic/v1/messages", None, None)
            .unwrap();
        assert_eq!(anthropic.url, "http://127.0.0.1:10/v1/messages");

        let gemini = router()
            .resolve(
                "/gemini/v1beta/models/gemini:generateContent",
                Some("key=abc"),
                None,
            )
            .unwrap();
        assert_eq!(
            gemini.url,
            "http://127.0.0.1:11/v1beta/models/gemini:generateContent?key=abc"
        );

        let mcp = router().resolve("/mcp", None, None).unwrap();
        assert_eq!(mcp.forwarded_path, "/");
        assert_eq!(mcp.url, "http://127.0.0.1:12/");
    }

    #[test]
    fn uses_default_upstream_when_no_prefix_matches() {
        let resolved = router()
            .resolve("/v1/models", Some("limit=10"), None)
            .unwrap();
        assert_eq!(resolved.matched_prefix, None);
        assert_eq!(resolved.forwarded_path, "/v1/models");
        assert_eq!(resolved.url, "http://127.0.0.1:13/v1/models?limit=10");
    }

    #[test]
    fn header_override_wins_and_still_strips_prefix() {
        let resolved = router()
            .resolve(
                "/openai/v1/chat/completions",
                Some("x=1"),
                Some("http://127.0.0.1:99"),
            )
            .unwrap();
        assert_eq!(resolved.upstream_base, "http://127.0.0.1:99");
        assert_eq!(resolved.url, "http://127.0.0.1:99/v1/chat/completions?x=1");
        assert_eq!(resolved.matched_prefix.as_deref(), Some("/openai"));
    }

    #[test]
    fn longest_prefix_wins() {
        let mut router = UpstreamRouter::new();
        router.insert("/openai", "http://openai.test");
        router.insert("/openai/internal", "http://internal.test");
        let resolved = router
            .resolve("/openai/internal/v1/chat/completions", None, None)
            .unwrap();
        assert_eq!(resolved.upstream_base, "http://internal.test");
        assert_eq!(resolved.forwarded_path, "/v1/chat/completions");
    }

    #[test]
    fn missing_route_is_invalid_config() {
        let err = UpstreamRouter::new()
            .resolve("/v1/chat/completions", None, None)
            .unwrap_err();
        assert!(err.to_string().contains("no upstream configured"));
    }

    #[test]
    fn prefix_does_not_match_partial_segment() {
        let mut router = UpstreamRouter::new();
        router.insert("/mcp", "http://mcp.test");
        router.default_upstream = Some("http://default.test".into());
        let resolved = router.resolve("/mcpfoo", None, None).unwrap();
        assert_eq!(resolved.url, "http://default.test/mcpfoo");
    }

    #[test]
    fn from_routes_normalizes_prefixes() {
        let router = UpstreamRouter::from_routes([("openai/", "http://openai.test")]);
        let resolved = router
            .resolve("/openai/v1/chat/completions", None, None)
            .unwrap();
        assert_eq!(resolved.url, "http://openai.test/v1/chat/completions");
        assert_eq!(router.routes()[0].prefix, "/openai");
    }
}

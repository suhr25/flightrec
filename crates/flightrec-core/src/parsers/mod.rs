//! Protocol parser trait and registry for classifying recorded interactions.

pub mod anthropic;
pub mod gemini;
pub mod mcp;
pub mod openai;

pub use anthropic::AnthropicParser;
pub use gemini::GeminiParser;
pub use mcp::McpParser;
pub use openai::OpenAiParser;

use crate::cassette::{Provider, RecordedRequest, RecordedResponse, SemanticStep};

/// Classifies a recorded request and extracts a [`SemanticStep`] when possible.
pub trait ProtocolParser: Send + Sync {
    /// Provider this parser is responsible for.
    fn provider(&self) -> Provider;

    /// Returns true when this parser should handle `req`.
    fn matches(&self, req: &RecordedRequest) -> bool;

    /// Parse a matching request/response pair into a semantic step.
    fn parse(&self, req: &RecordedRequest, res: &RecordedResponse) -> Option<SemanticStep>;
}

/// Ordered collection of protocol parsers.
///
/// [`ParserRegistry::parse`] returns the first matching parser's provider and
/// parse result. When no parser matches, the provider is [`Provider::Unknown`].
#[derive(Default)]
pub struct ParserRegistry {
    parsers: Vec<Box<dyn ProtocolParser>>,
}

impl ParserRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            parsers: Vec::new(),
        }
    }

    /// Registry populated with the built-in protocol parsers.
    pub fn with_defaults() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(OpenAiParser));
        registry.register(Box::new(AnthropicParser));
        registry.register(Box::new(GeminiParser));
        registry.register(Box::new(McpParser));
        registry
    }

    /// Append `parser`. Earlier parsers take precedence.
    pub fn register(&mut self, parser: Box<dyn ProtocolParser>) {
        self.parsers.push(parser);
    }

    /// Dispatch `req`/`res` to the first matching parser.
    pub fn parse(
        &self,
        req: &RecordedRequest,
        res: &RecordedResponse,
    ) -> (Provider, Option<SemanticStep>) {
        for parser in &self.parsers {
            if parser.matches(req) {
                return (parser.provider(), parser.parse(req, res));
            }
        }
        (Provider::Unknown, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cassette::{BodyPayload, McpStep};
    use std::collections::BTreeMap;

    struct PrefixParser {
        provider: Provider,
        prefix: &'static str,
        step: SemanticStep,
    }

    impl ProtocolParser for PrefixParser {
        fn provider(&self) -> Provider {
            self.provider
        }

        fn matches(&self, req: &RecordedRequest) -> bool {
            req.path.starts_with(self.prefix)
        }

        fn parse(&self, _req: &RecordedRequest, _res: &RecordedResponse) -> Option<SemanticStep> {
            Some(self.step.clone())
        }
    }

    struct SilentParser;

    impl ProtocolParser for SilentParser {
        fn provider(&self) -> Provider {
            Provider::Gemini
        }

        fn matches(&self, req: &RecordedRequest) -> bool {
            req.path.contains("generateContent")
        }

        fn parse(&self, _req: &RecordedRequest, _res: &RecordedResponse) -> Option<SemanticStep> {
            None
        }
    }

    fn request(path: &str) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://example.test{path}"),
            path: path.into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        }
    }

    fn response() -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
            sse_events: None,
        }
    }

    #[test]
    fn registry_dispatches_to_first_matching_parser() {
        let mut registry = ParserRegistry::new();
        registry.register(Box::new(PrefixParser {
            provider: Provider::OpenAi,
            prefix: "/v1/",
            step: SemanticStep::HttpCall {
                description: "openai".into(),
            },
        }));
        registry.register(Box::new(PrefixParser {
            provider: Provider::Mcp,
            prefix: "/mcp",
            step: SemanticStep::McpCall(McpStep {
                method: "tools/list".into(),
                jsonrpc_id: None,
                tool_name: None,
                arguments: None,
                is_error: false,
                result_preview: None,
            }),
        }));
        registry.register(Box::new(PrefixParser {
            provider: Provider::Anthropic,
            prefix: "/v1/",
            step: SemanticStep::HttpCall {
                description: "anthropic-should-not-win".into(),
            },
        }));

        let (provider, semantic) = registry.parse(&request("/v1/chat/completions"), &response());
        assert_eq!(provider, Provider::OpenAi);
        assert_eq!(
            semantic,
            Some(SemanticStep::HttpCall {
                description: "openai".into()
            })
        );

        let (provider, semantic) = registry.parse(&request("/mcp"), &response());
        assert_eq!(provider, Provider::Mcp);
        match semantic {
            Some(SemanticStep::McpCall(step)) => assert_eq!(step.method, "tools/list"),
            other => panic!("expected MCP step, got {other:?}"),
        }
    }

    #[test]
    fn unmatched_request_returns_unknown_provider() {
        let registry = ParserRegistry::new();
        let (provider, semantic) = registry.parse(&request("/health"), &response());
        assert_eq!(provider, Provider::Unknown);
        assert_eq!(semantic, None);
    }

    #[test]
    fn matching_parser_may_return_no_semantic_step() {
        let mut registry = ParserRegistry::new();
        registry.register(Box::new(SilentParser));
        let (provider, semantic) = registry.parse(
            &request("/v1beta/models/gemini:generateContent"),
            &response(),
        );
        assert_eq!(provider, Provider::Gemini);
        assert_eq!(semantic, None);
    }

    #[test]
    fn default_registry_is_empty() {
        let registry = ParserRegistry::default();
        let (provider, semantic) = registry.parse(&request("/v1/messages"), &response());
        assert_eq!(provider, Provider::Unknown);
        assert!(semantic.is_none());
    }

    #[test]
    fn with_defaults_registers_all_builtin_parsers() {
        let registry = ParserRegistry::with_defaults();

        let openai_req = RecordedRequest {
            method: "POST".into(),
            url: "https://api.openai.com/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(serde_json::json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "hello"}]
            })),
        };
        let openai_res = RecordedResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: BodyPayload::Json(serde_json::json!({
                "choices": [{"message": {"content": "hi"}, "finish_reason": "stop"}]
            })),
            sse_events: None,
        };
        let (provider, semantic) = registry.parse(&openai_req, &openai_res);
        assert_eq!(provider, Provider::OpenAi);
        match semantic {
            Some(SemanticStep::LlmCall(step)) => {
                assert_eq!(step.model, "gpt-4o");
                assert_eq!(step.output_text.as_deref(), Some("hi"));
            }
            other => panic!("expected LLM step, got {other:?}"),
        }

        let anthropic_req = RecordedRequest {
            method: "POST".into(),
            url: "https://api.anthropic.com/v1/messages".into(),
            path: "/v1/messages".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(serde_json::json!({
                "model": "model-a",
                "max_tokens": 16,
                "messages": [{"role": "user", "content": "hello"}]
            })),
        };
        let (provider, _) = registry.parse(&anthropic_req, &response());
        assert_eq!(provider, Provider::Anthropic);

        let gemini_req = RecordedRequest {
            method: "POST".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/models/gemini:generateContent"
                .into(),
            path: "/v1beta/models/gemini:generateContent".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(serde_json::json!({
                "contents": [{"role": "user", "parts": [{"text": "hello"}]}]
            })),
        };
        let (provider, _) = registry.parse(&gemini_req, &response());
        assert_eq!(provider, Provider::Gemini);

        let mcp_req = RecordedRequest {
            method: "POST".into(),
            url: "https://example.test/mcp".into(),
            path: "/mcp".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list"
            })),
        };
        let (provider, semantic) = registry.parse(&mcp_req, &response());
        assert_eq!(provider, Provider::Mcp);
        match semantic {
            Some(SemanticStep::McpCall(step)) => assert_eq!(step.method, "tools/list"),
            other => panic!("expected MCP step, got {other:?}"),
        }
    }
}

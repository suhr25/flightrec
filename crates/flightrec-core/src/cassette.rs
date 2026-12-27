//! Versioned cassette schema and deterministic JSON serialization.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::error::{FlightrecError, Result};
use crate::pricing::{PricingCatalog, TokenUsage};

/// Current cassette schema version written by this crate.
pub const CASSETTE_SCHEMA_VERSION: u32 = 1;

/// Upstream provider or protocol family for a recorded interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    OpenAi,
    Anthropic,
    Gemini,
    Mcp,
    Unknown,
}

impl fmt::Display for Provider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::Mcp => "mcp",
            Self::Unknown => "unknown",
        })
    }
}

/// Recorded HTTP body, stored as JSON, text, or base64-encoded bytes.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum BodyPayload {
    #[default]
    Empty,
    Json(Value),
    Text(String),
    Base64(String),
}

impl BodyPayload {
    /// Returns the JSON value when this payload is [`BodyPayload::Json`].
    pub fn as_json(&self) -> Option<&Value> {
        match self {
            Self::Json(value) => Some(value),
            _ => None,
        }
    }

    /// Returns the text when this payload is [`BodyPayload::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }

    /// Classify `bytes` using `content_type` and UTF-8 validity.
    ///
    /// Empty input becomes [`BodyPayload::Empty`]. JSON content types, or UTF-8
    /// that parses as JSON, become [`BodyPayload::Json`]. Other UTF-8 becomes
    /// [`BodyPayload::Text`]. Remaining bytes are stored as base64.
    pub fn from_bytes(bytes: &[u8], content_type: Option<&str>) -> Self {
        if bytes.is_empty() {
            return Self::Empty;
        }

        let media_type = content_type.map(media_type);
        let json_hint = media_type.as_deref().is_some_and(is_json_media_type);

        if let Ok(text) = std::str::from_utf8(bytes) {
            if json_hint || looks_like_json(text) {
                if let Ok(value) = serde_json::from_str::<Value>(text) {
                    return Self::Json(value);
                }
            }
            return Self::Text(text.to_string());
        }

        Self::Base64(BASE64.encode(bytes))
    }

    /// Reconstruct the original body bytes.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Empty => Ok(Vec::new()),
            Self::Json(value) => Ok(serde_json::to_vec(value)?),
            Self::Text(text) => Ok(text.as_bytes().to_vec()),
            Self::Base64(encoded) => BASE64.decode(encoded).map_err(|err| {
                FlightrecError::invalid_cassette(format!("invalid base64 body payload: {err}"))
            }),
        }
    }
}

/// One server-sent event captured from a streaming response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseChunk {
    pub offset_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    pub data: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// Recorded HTTP request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub method: String,
    pub url: String,
    pub path: String,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: BodyPayload,
}

/// Recorded HTTP response, including optional SSE chunks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub body: BodyPayload,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sse_events: Option<Vec<SseChunk>>,
}

/// Tool invocation extracted from an LLM response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub name: String,
    pub arguments: Value,
}

/// Semantic summary of a model call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmStep {
    pub provider: Provider,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub messages_count: usize,
    #[serde(default)]
    pub tool_definitions: Vec<String>,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    pub streaming: bool,
}

/// Semantic summary of an MCP JSON-RPC call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpStep {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jsonrpc_id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Value>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_preview: Option<String>,
}

/// Parsed meaning of a recorded request/response pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SemanticStep {
    LlmCall(LlmStep),
    McpCall(McpStep),
    HttpCall { description: String },
}

/// One recorded request/response pair.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Interaction {
    pub index: usize,
    pub id: String,
    pub timestamp: DateTime<Utc>,
    pub offset_ms: u64,
    pub duration_ms: u64,
    pub provider: Provider,
    pub request: RecordedRequest,
    pub response: RecordedResponse,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic: Option<SemanticStep>,
}

/// Aggregate statistics stored on cassette metadata.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct CassetteSummary {
    pub total_interactions: usize,
    pub llm_calls: usize,
    pub mcp_calls: usize,
    pub tool_calls: usize,
    #[serde(default)]
    pub total_tokens: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_cost_usd: Option<f64>,
    pub total_duration_ms: u64,
    #[serde(default)]
    pub providers: Vec<Provider>,
}

/// Identifying metadata for a cassette recording.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CassetteMetadata {
    pub id: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub command: Vec<String>,
    pub flightrec_version: String,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    pub summary: CassetteSummary,
}

/// A recorded session: metadata plus ordered interactions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cassette {
    pub schema_version: u32,
    pub metadata: CassetteMetadata,
    #[serde(default)]
    pub interactions: Vec<Interaction>,
}

impl Cassette {
    /// Create an empty cassette with a new identifier and the current schema.
    pub fn new(name: impl Into<String>, command: Vec<String>) -> Self {
        Self {
            schema_version: CASSETTE_SCHEMA_VERSION,
            metadata: CassetteMetadata {
                id: Uuid::new_v4().to_string(),
                name: name.into(),
                created_at: Utc::now(),
                command,
                flightrec_version: env!("CARGO_PKG_VERSION").to_string(),
                environment: BTreeMap::new(),
                tags: BTreeMap::new(),
                summary: CassetteSummary::default(),
            },
            interactions: Vec::new(),
        }
    }

    /// Append `interaction` to this cassette.
    pub fn push_interaction(&mut self, interaction: Interaction) {
        self.interactions.push(interaction);
    }

    /// Recompute [`CassetteMetadata::summary`] from the recorded interactions.
    ///
    /// Token totals are summed from LLM usage. Cost uses a stored `cost_usd`
    /// when present, otherwise [`PricingCatalog::estimate_cost_usd`]. The
    /// estimated cost is `None` when no LLM call produced a cost.
    pub fn recompute_summary(&mut self, pricing: &PricingCatalog) {
        let mut summary = CassetteSummary {
            total_interactions: self.interactions.len(),
            ..CassetteSummary::default()
        };
        let mut providers = BTreeSet::new();
        let mut cost_sum = 0.0;
        let mut saw_cost = false;

        for interaction in &self.interactions {
            providers.insert(interaction.provider);
            summary.total_duration_ms = summary
                .total_duration_ms
                .saturating_add(interaction.duration_ms);

            match &interaction.semantic {
                Some(SemanticStep::LlmCall(step)) => {
                    summary.llm_calls += 1;
                    summary.tool_calls += step.tool_calls.len();
                    if let Some(usage) = &step.usage {
                        add_usage(&mut summary.total_tokens, usage);
                    }
                    let cost = step.cost_usd.or_else(|| {
                        step.usage
                            .as_ref()
                            .and_then(|usage| pricing.estimate_cost_usd(&step.model, usage))
                    });
                    if let Some(cost) = cost {
                        cost_sum += cost;
                        saw_cost = true;
                    }
                }
                Some(SemanticStep::McpCall(_)) => {
                    summary.mcp_calls += 1;
                }
                Some(SemanticStep::HttpCall { .. }) | None => {}
            }
        }

        summary.providers = providers.into_iter().collect();
        summary.estimated_cost_usd = saw_cost.then_some(cost_sum);
        self.metadata.summary = summary;
    }

    /// Serialize this cassette as pretty JSON with deterministic key order.
    pub fn to_json_pretty(&self) -> Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Deserialize a cassette and reject schema versions newer than this build.
    pub fn from_json_str(s: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(s)?;
        let found = schema_version_from_value(&value)?;
        if found > CASSETTE_SCHEMA_VERSION {
            return Err(FlightrecError::unsupported_schema_version(
                found,
                CASSETTE_SCHEMA_VERSION,
            ));
        }
        serde_json::from_value(value).map_err(FlightrecError::from)
    }

    /// Write pretty JSON to `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let json = self.to_json_pretty()?;
        fs::write(path, json).map_err(|source| FlightrecError::io_at(path, source))?;
        Ok(())
    }

    /// Load a cassette from `path`.
    pub fn load_from_path(path: &Path) -> Result<Self> {
        let json =
            fs::read_to_string(path).map_err(|source| FlightrecError::io_at(path, source))?;
        Self::from_json_str(&json)
    }

    /// Load a cassette from a filesystem path.
    ///
    /// This is an alias for [`Cassette::load_from_path`].
    pub fn load_from_file(path: impl AsRef<Path>) -> Result<Self> {
        Self::load_from_path(path.as_ref())
    }
}

fn schema_version_from_value(value: &Value) -> Result<u32> {
    match value.get("schema_version") {
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|version| u32::try_from(version).ok())
            .ok_or_else(|| {
                FlightrecError::invalid_cassette(
                    "schema_version must be an unsigned 32-bit integer",
                )
            }),
        Some(_) => Err(FlightrecError::invalid_cassette(
            "schema_version must be an unsigned 32-bit integer",
        )),
        None => Err(FlightrecError::invalid_cassette("missing schema_version")),
    }
}

fn add_usage(total: &mut TokenUsage, usage: &TokenUsage) {
    total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
    total.cached_input_tokens = total
        .cached_input_tokens
        .saturating_add(usage.cached_input_tokens);
    total.total_tokens = total.total_tokens.saturating_add(usage.total_tokens);
}

fn media_type(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or(content_type)
        .trim()
        .to_ascii_lowercase()
}

fn is_json_media_type(media_type: &str) -> bool {
    media_type == "application/json" || media_type.ends_with("+json") || media_type == "text/json"
}

fn looks_like_json(text: &str) -> bool {
    let trimmed = text.trim_start();
    trimmed.starts_with('{') || trimmed.starts_with('[')
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;

    fn fixed_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn usage(input: u64, output: u64, cached: u64) -> TokenUsage {
        TokenUsage {
            input_tokens: input,
            output_tokens: output,
            cached_input_tokens: cached,
            total_tokens: input + output,
        }
    }

    fn request(
        path: &str,
        headers: BTreeMap<String, String>,
        body: BodyPayload,
    ) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://api.example.test{path}"),
            path: path.into(),
            headers,
            body,
        }
    }

    fn response(body: BodyPayload) -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body,
            sse_events: None,
        }
    }

    fn llm_interaction(
        index: usize,
        provider: Provider,
        model: &str,
        usage: Option<TokenUsage>,
        cost_usd: Option<f64>,
        tool_calls: Vec<ToolCall>,
        duration_ms: u64,
    ) -> Interaction {
        Interaction {
            index,
            id: format!("interaction-{index}"),
            timestamp: fixed_time(),
            offset_ms: index as u64 * 10,
            duration_ms,
            provider,
            request: request(
                "/v1/chat/completions",
                BTreeMap::from([("content-type".into(), "application/json".into())]),
                BodyPayload::Json(json!({"model": model})),
            ),
            response: response(BodyPayload::Json(json!({"ok": true}))),
            semantic: Some(SemanticStep::LlmCall(LlmStep {
                provider,
                model: model.into(),
                system_prompt: Some("You are a helpful assistant.".into()),
                messages_count: 2,
                tool_definitions: vec!["lookup".into()],
                tool_calls,
                output_text: Some("done".into()),
                finish_reason: Some("stop".into()),
                usage,
                cost_usd,
                streaming: false,
            })),
        }
    }

    fn sample_cassette() -> Cassette {
        let mut cassette = Cassette::new("demo-run", vec!["python".into(), "agent.py".into()]);
        cassette.metadata.id = "cassette-fixed-id".into();
        cassette.metadata.created_at = fixed_time();
        cassette.metadata.environment = BTreeMap::from([
            ("RUST_LOG".into(), "info".into()),
            ("APP_ENV".into(), "test".into()),
        ]);
        cassette.metadata.tags = BTreeMap::from([
            ("suite".into(), "unit".into()),
            ("owner".into(), "core".into()),
        ]);

        let mut headers = BTreeMap::new();
        headers.insert("x-request-id".into(), "req-2".into());
        headers.insert("authorization".into(), "[REDACTED]".into());
        headers.insert("content-type".into(), "application/json".into());

        cassette.push_interaction(Interaction {
            index: 0,
            id: "interaction-0".into(),
            timestamp: fixed_time(),
            offset_ms: 0,
            duration_ms: 42,
            provider: Provider::OpenAi,
            request: request(
                "/v1/chat/completions",
                headers,
                BodyPayload::Json(json!({
                    "model": "gpt-4o",
                    "messages": [{"role": "user", "content": "hello"}]
                })),
            ),
            response: RecordedResponse {
                status: 200,
                headers: BTreeMap::from([
                    ("content-type".into(), "text/event-stream".into()),
                    ("cache-control".into(), "no-cache".into()),
                ]),
                body: BodyPayload::Empty,
                sse_events: Some(vec![
                    SseChunk {
                        offset_ms: 5,
                        event: Some("message".into()),
                        data: "{\"delta\":\"hi\"}".into(),
                        id: Some("1".into()),
                    },
                    SseChunk {
                        offset_ms: 12,
                        event: None,
                        data: "[DONE]".into(),
                        id: None,
                    },
                ]),
            },
            semantic: Some(SemanticStep::LlmCall(LlmStep {
                provider: Provider::OpenAi,
                model: "gpt-4o".into(),
                system_prompt: None,
                messages_count: 1,
                tool_definitions: vec![],
                tool_calls: vec![ToolCall {
                    id: Some("call_1".into()),
                    name: "lookup".into(),
                    arguments: json!({"q": "hello"}),
                }],
                output_text: Some("hi".into()),
                finish_reason: Some("tool_calls".into()),
                usage: Some(usage(12, 4, 0)),
                cost_usd: None,
                streaming: true,
            })),
        });

        cassette.push_interaction(Interaction {
            index: 1,
            id: "interaction-1".into(),
            timestamp: fixed_time(),
            offset_ms: 50,
            duration_ms: 8,
            provider: Provider::Mcp,
            request: request(
                "/mcp",
                BTreeMap::from([("content-type".into(), "application/json".into())]),
                BodyPayload::Json(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": {"name": "lookup"}
                })),
            ),
            response: response(BodyPayload::Json(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"ok": true}
            }))),
            semantic: Some(SemanticStep::McpCall(McpStep {
                method: "tools/call".into(),
                jsonrpc_id: Some(json!(1)),
                tool_name: Some("lookup".into()),
                arguments: Some(json!({"q": "hello"})),
                is_error: false,
                result_preview: Some("{\"ok\":true}".into()),
            })),
        });

        cassette.push_interaction(Interaction {
            index: 2,
            id: "interaction-2".into(),
            timestamp: fixed_time(),
            offset_ms: 60,
            duration_ms: 3,
            provider: Provider::Unknown,
            request: request("/health", BTreeMap::new(), BodyPayload::Text("ping".into())),
            response: RecordedResponse {
                status: 200,
                headers: BTreeMap::from([("content-type".into(), "text/plain".into())]),
                body: BodyPayload::Text("pong".into()),
                sse_events: None,
            },
            semantic: Some(SemanticStep::HttpCall {
                description: "health check".into(),
            }),
        });

        cassette
    }

    #[test]
    fn provider_display_and_order_are_stable() {
        assert_eq!(Provider::OpenAi.to_string(), "openai");
        assert_eq!(Provider::Anthropic.to_string(), "anthropic");
        assert_eq!(Provider::Gemini.to_string(), "gemini");
        assert_eq!(Provider::Mcp.to_string(), "mcp");
        assert_eq!(Provider::Unknown.to_string(), "unknown");

        let json = serde_json::to_string(&Provider::OpenAi).unwrap();
        assert_eq!(json, "\"openai\"");
        let decoded: Provider = serde_json::from_str("\"mcp\"").unwrap();
        assert_eq!(decoded, Provider::Mcp);

        let mut providers = vec![Provider::Unknown, Provider::OpenAi, Provider::Mcp];
        providers.sort();
        assert_eq!(
            providers,
            vec![Provider::OpenAi, Provider::Mcp, Provider::Unknown]
        );
    }

    #[test]
    fn cassette_new_sets_schema_and_identity() {
        let cassette = Cassette::new("session", vec!["flightrec".into(), "record".into()]);
        assert_eq!(cassette.schema_version, CASSETTE_SCHEMA_VERSION);
        assert_eq!(cassette.metadata.name, "session");
        assert_eq!(
            cassette.metadata.command,
            vec!["flightrec".to_string(), "record".to_string()]
        );
        assert_eq!(
            cassette.metadata.flightrec_version,
            env!("CARGO_PKG_VERSION")
        );
        assert!(!cassette.metadata.id.is_empty());
        assert!(cassette.interactions.is_empty());
        assert_eq!(cassette.metadata.summary.total_interactions, 0);
    }

    #[test]
    fn pretty_json_round_trip_is_deterministic() {
        let mut cassette = sample_cassette();
        cassette.recompute_summary(&PricingCatalog::new());

        let first = cassette.to_json_pretty().expect("serialize");
        let second = cassette.to_json_pretty().expect("serialize again");
        assert_eq!(first, second);

        let decoded = Cassette::from_json_str(&first).expect("deserialize");
        assert_eq!(decoded, cassette);
        assert_eq!(decoded.to_json_pretty().expect("re-serialize"), first);

        let auth_pos = first
            .find("\"authorization\"")
            .expect("authorization header");
        let content_pos = first.find("\"content-type\"").expect("content-type header");
        let request_id_pos = first.find("\"x-request-id\"").expect("x-request-id header");
        assert!(auth_pos < content_pos && content_pos < request_id_pos);

        let env_app = first.find("\"APP_ENV\"").expect("APP_ENV");
        let env_log = first.find("\"RUST_LOG\"").expect("RUST_LOG");
        assert!(env_app < env_log);

        assert!(first.contains("\"type\": \"llm_call\""));
        assert!(first.contains("\"type\": \"mcp_call\""));
        assert!(first.contains("\"type\": \"http_call\""));
    }

    #[test]
    fn body_payload_json_text_and_base64_round_trip() {
        let json_bytes = br#"{"model":"gpt-4o","n":1}"#;
        let json_body =
            BodyPayload::from_bytes(json_bytes, Some("application/json; charset=utf-8"));
        assert_eq!(
            json_body.as_json(),
            Some(&json!({"model": "gpt-4o", "n": 1}))
        );
        assert_eq!(
            json_body.to_bytes().unwrap(),
            br#"{"model":"gpt-4o","n":1}"#
        );

        let text_body = BodyPayload::from_bytes(b"plain prompt", Some("text/plain"));
        assert_eq!(text_body.as_text(), Some("plain prompt"));
        assert_eq!(text_body.to_bytes().unwrap(), b"plain prompt");

        let binary = [0_u8, 159, 146, 150, 255];
        let binary_body = BodyPayload::from_bytes(&binary, Some("application/octet-stream"));
        match &binary_body {
            BodyPayload::Base64(encoded) => {
                assert_eq!(encoded, &BASE64.encode(binary));
            }
            other => panic!("expected base64 payload, got {other:?}"),
        }
        assert_eq!(binary_body.to_bytes().unwrap(), binary);

        assert_eq!(
            BodyPayload::from_bytes(&[], Some("application/json")),
            BodyPayload::Empty
        );
        assert_eq!(BodyPayload::Empty.to_bytes().unwrap(), Vec::<u8>::new());

        for payload in [json_body, text_body, binary_body, BodyPayload::Empty] {
            let encoded = serde_json::to_string(&payload).unwrap();
            let decoded: BodyPayload = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, payload);
            assert_eq!(decoded.to_bytes().unwrap(), payload.to_bytes().unwrap());
        }
    }

    #[test]
    fn utf8_json_without_content_type_is_detected() {
        let body = BodyPayload::from_bytes(br#"[{"id":1}]"#, None);
        assert_eq!(body.as_json(), Some(&json!([{"id": 1}])));
    }

    #[test]
    fn invalid_base64_payload_is_rejected() {
        let err = BodyPayload::Base64("%%%not-base64%%%".into())
            .to_bytes()
            .unwrap_err();
        assert!(matches!(err, FlightrecError::InvalidCassette(_)));
        assert!(err.to_string().contains("invalid base64 body payload"));
    }

    #[test]
    fn unsupported_schema_version_is_rejected() {
        let mut cassette = sample_cassette();
        cassette.schema_version = CASSETTE_SCHEMA_VERSION + 1;
        let json = serde_json::to_string(&cassette).unwrap();
        let err = Cassette::from_json_str(&json).unwrap_err();
        match err {
            FlightrecError::UnsupportedSchemaVersion { found, supported } => {
                assert_eq!(found, CASSETTE_SCHEMA_VERSION + 1);
                assert_eq!(supported, CASSETTE_SCHEMA_VERSION);
            }
            other => panic!("expected UnsupportedSchemaVersion, got {other:?}"),
        }
    }

    #[test]
    fn missing_schema_version_is_invalid() {
        let err = Cassette::from_json_str(r#"{"metadata":{},"interactions":[]}"#).unwrap_err();
        assert!(matches!(err, FlightrecError::InvalidCassette(_)));
        assert!(err.to_string().contains("missing schema_version"));
    }

    #[test]
    fn recompute_summary_aggregates_usage_cost_and_providers() {
        let mut cassette = Cassette::new("summary", vec!["run".into()]);
        cassette.push_interaction(llm_interaction(
            0,
            Provider::OpenAi,
            "gpt-4o",
            Some(usage(1_000_000, 500_000, 0)),
            None,
            vec![ToolCall {
                id: Some("call_a".into()),
                name: "lookup".into(),
                arguments: json!({}),
            }],
            20,
        ));
        cassette.push_interaction(llm_interaction(
            1,
            Provider::Anthropic,
            "gpt-4o-mini",
            Some(usage(1_000_000, 1_000_000, 0)),
            Some(1.23),
            vec![],
            30,
        ));
        cassette.push_interaction(Interaction {
            index: 2,
            id: "mcp".into(),
            timestamp: fixed_time(),
            offset_ms: 50,
            duration_ms: 5,
            provider: Provider::Mcp,
            request: request("/mcp", BTreeMap::new(), BodyPayload::Empty),
            response: response(BodyPayload::Empty),
            semantic: Some(SemanticStep::McpCall(McpStep {
                method: "tools/list".into(),
                jsonrpc_id: Some(json!("abc")),
                tool_name: None,
                arguments: None,
                is_error: false,
                result_preview: None,
            })),
        });
        cassette.push_interaction(llm_interaction(
            3,
            Provider::Gemini,
            "unknown-local-model",
            Some(usage(10, 10, 0)),
            None,
            vec![
                ToolCall {
                    id: None,
                    name: "a".into(),
                    arguments: json!({}),
                },
                ToolCall {
                    id: None,
                    name: "b".into(),
                    arguments: json!({}),
                },
            ],
            7,
        ));

        cassette.recompute_summary(&PricingCatalog::new());
        let summary = &cassette.metadata.summary;
        assert_eq!(summary.total_interactions, 4);
        assert_eq!(summary.llm_calls, 3);
        assert_eq!(summary.mcp_calls, 1);
        assert_eq!(summary.tool_calls, 3);
        assert_eq!(summary.total_tokens.input_tokens, 2_000_010);
        assert_eq!(summary.total_tokens.output_tokens, 1_500_010);
        assert_eq!(summary.total_tokens.total_tokens, 3_500_020);
        assert_eq!(summary.total_duration_ms, 62);
        assert_eq!(
            summary.providers,
            vec![
                Provider::OpenAi,
                Provider::Anthropic,
                Provider::Gemini,
                Provider::Mcp
            ]
        );

        // gpt-4o: 1M input * $2.50 + 0.5M output * $10.00 = $7.50
        // stored gpt-4o-mini cost: $1.23
        // unknown gemini model contributes no cost
        let cost = summary.estimated_cost_usd.expect("known costs");
        assert!((cost - (7.50 + 1.23)).abs() < 1e-12, "cost {cost}");
    }

    #[test]
    fn recompute_summary_without_costs_leaves_estimate_empty() {
        let mut cassette = Cassette::new("no-cost", vec![]);
        cassette.push_interaction(llm_interaction(
            0,
            Provider::Unknown,
            "mystery-model",
            Some(usage(3, 2, 0)),
            None,
            vec![],
            1,
        ));
        cassette.recompute_summary(&PricingCatalog::new());
        assert_eq!(cassette.metadata.summary.estimated_cost_usd, None);
        assert_eq!(cassette.metadata.summary.llm_calls, 1);
        assert_eq!(cassette.metadata.summary.total_tokens.total_tokens, 5);
    }

    #[test]
    fn save_and_load_round_trip_through_temp_dir() {
        let dir = TestTempDir::new();
        let path = dir.path().join("session.cassette.json");

        let mut cassette = sample_cassette();
        cassette.recompute_summary(&PricingCatalog::new());
        cassette.save_to_path(&path).expect("save");

        let loaded = Cassette::load_from_path(&path).expect("load");
        assert_eq!(loaded, cassette);
        let loaded_from_file = Cassette::load_from_file(&path).expect("load from file");
        assert_eq!(loaded_from_file, cassette);
        assert_eq!(
            loaded.to_json_pretty().unwrap(),
            cassette.to_json_pretty().unwrap()
        );
    }

    #[test]
    fn load_from_missing_path_includes_path_in_error() {
        let dir = TestTempDir::new();
        let path = dir.path().join("missing.cassette.json");
        let err = Cassette::load_from_path(&path).unwrap_err();
        assert_eq!(err.io_path(), Some(path.as_path()));
    }

    struct TestTempDir {
        path: std::path::PathBuf,
    }

    impl TestTempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("flightrec-cassette-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

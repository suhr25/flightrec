//! Anthropic Messages API protocol parser.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::cassette::{
    BodyPayload, LlmStep, Provider, RecordedRequest, RecordedResponse, SemanticStep, SseChunk,
    ToolCall,
};
use crate::pricing::TokenUsage;

use super::ProtocolParser;

const MESSAGES_PATHS: &[&str] = &["/v1/messages", "/messages"];

/// Parses Anthropic Messages API request and response payloads.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AnthropicParser;

impl ProtocolParser for AnthropicParser {
    fn provider(&self) -> Provider {
        Provider::Anthropic
    }

    fn matches(&self, req: &RecordedRequest) -> bool {
        is_messages_path(&req.path)
            || has_header(&req.headers, "anthropic-version")
            || host_is_anthropic(&req.url)
    }

    fn parse(&self, req: &RecordedRequest, res: &RecordedResponse) -> Option<SemanticStep> {
        let request_json = payload_json(&req.body)?;
        let request_fields = parse_request(&request_json);

        let sse_events = res
            .sse_events
            .as_deref()
            .filter(|events| !events.is_empty());
        let streaming = request_fields.streaming || sse_events.is_some();
        let response_fields = if let Some(events) = sse_events {
            parse_streaming_response(events)
        } else {
            parse_non_streaming_response(res)
        };

        let model = request_fields
            .model
            .or(response_fields.model)
            .unwrap_or_default();

        Some(SemanticStep::LlmCall(LlmStep {
            provider: Provider::Anthropic,
            model,
            system_prompt: request_fields.system_prompt,
            messages_count: request_fields.messages_count,
            tool_definitions: request_fields.tool_definitions,
            tool_calls: response_fields.tool_calls,
            output_text: response_fields.output_text,
            finish_reason: response_fields.finish_reason,
            usage: response_fields.usage,
            cost_usd: None,
            streaming,
        }))
    }
}

struct RequestFields {
    model: Option<String>,
    system_prompt: Option<String>,
    messages_count: usize,
    tool_definitions: Vec<String>,
    streaming: bool,
}

struct ResponseFields {
    model: Option<String>,
    tool_calls: Vec<ToolCall>,
    output_text: Option<String>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
}

#[derive(Default)]
struct StreamBlock {
    kind: StreamBlockKind,
    text: String,
    tool_id: Option<String>,
    tool_name: String,
    input_json: String,
    input_value: Option<Value>,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum StreamBlockKind {
    #[default]
    Other,
    Text,
    ToolUse,
}

fn parse_request(body: &Value) -> RequestFields {
    RequestFields {
        model: string_field(body, "model"),
        system_prompt: parse_system_prompt(body.get("system")),
        messages_count: body
            .get("messages")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0),
        tool_definitions: parse_tool_names(body.get("tools")),
        streaming: body.get("stream").and_then(Value::as_bool).unwrap_or(false),
    }
}

fn parse_system_prompt(system: Option<&Value>) -> Option<String> {
    match system? {
        Value::String(text) => nonempty(text.clone()),
        Value::Array(blocks) => {
            let joined = blocks
                .iter()
                .filter_map(text_block_content)
                .collect::<Vec<_>>()
                .join("");
            nonempty(joined)
        }
        _ => None,
    }
}

fn parse_tool_names(tools: Option<&Value>) -> Vec<String> {
    tools
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|tool| string_field(tool, "name"))
                .collect()
        })
        .unwrap_or_default()
}

fn parse_non_streaming_response(res: &RecordedResponse) -> ResponseFields {
    let Some(body) = payload_json(&res.body) else {
        return ResponseFields {
            model: None,
            tool_calls: Vec::new(),
            output_text: None,
            finish_reason: None,
            usage: None,
        };
    };

    let (output_text, tool_calls) = parse_content_blocks(body.get("content"));
    ResponseFields {
        model: string_field(&body, "model"),
        tool_calls,
        output_text,
        finish_reason: string_field(&body, "stop_reason"),
        usage: body.get("usage").and_then(parse_usage),
    }
}

fn parse_content_blocks(content: Option<&Value>) -> (Option<String>, Vec<ToolCall>) {
    let Some(blocks) = content.and_then(Value::as_array) else {
        return (None, Vec::new());
    };

    let mut texts = Vec::new();
    let mut tool_calls = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    texts.push(text);
                }
            }
            Some("tool_use") => {
                if let Some(call) = parse_tool_use_block(block) {
                    tool_calls.push(call);
                }
            }
            _ => {}
        }
    }

    (nonempty(texts.concat()), tool_calls)
}

fn parse_tool_use_block(block: &Value) -> Option<ToolCall> {
    let name = string_field(block, "name")?;
    Some(ToolCall {
        id: string_field(block, "id"),
        name,
        arguments: block.get("input").cloned().unwrap_or(Value::Null),
    })
}

fn parse_streaming_response(events: &[SseChunk]) -> ResponseFields {
    let mut model = None;
    let mut usage = TokenUsage::default();
    let mut saw_usage = false;
    let mut finish_reason = None;
    let mut blocks: BTreeMap<u64, StreamBlock> = BTreeMap::new();

    for event in events {
        let Some(payload) = sse_payload(event) else {
            continue;
        };
        let event_type = payload
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .unwrap_or("");

        match event_type {
            "message_start" => {
                if let Some(message) = payload.get("message") {
                    if model.is_none() {
                        model = string_field(message, "model");
                    }
                    if let Some(parsed) = message.get("usage").and_then(parse_usage) {
                        merge_usage(&mut usage, &parsed);
                        saw_usage = true;
                    }
                }
            }
            "content_block_start" => {
                let index = block_index(&payload);
                let block = payload.get("content_block").unwrap_or(&Value::Null);
                blocks.insert(index, start_stream_block(block));
            }
            "content_block_delta" => {
                let index = block_index(&payload);
                let entry = blocks.entry(index).or_default();
                apply_stream_delta(entry, payload.get("delta").unwrap_or(&Value::Null));
            }
            "message_delta" => {
                if let Some(delta) = payload.get("delta") {
                    if let Some(reason) = string_field(delta, "stop_reason") {
                        finish_reason = Some(reason);
                    }
                }
                if let Some(parsed) = payload.get("usage").and_then(parse_usage) {
                    merge_usage(&mut usage, &parsed);
                    saw_usage = true;
                }
            }
            _ => {}
        }
    }

    let (output_text, tool_calls) = finish_stream_blocks(blocks);
    ResponseFields {
        model,
        tool_calls,
        output_text,
        finish_reason,
        usage: saw_usage.then_some(finalize_usage(usage)),
    }
}

fn start_stream_block(block: &Value) -> StreamBlock {
    match block.get("type").and_then(Value::as_str) {
        Some("text") => StreamBlock {
            kind: StreamBlockKind::Text,
            text: block
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            ..StreamBlock::default()
        },
        Some("tool_use") => {
            let input = block.get("input").cloned();
            let input_json = match &input {
                Some(Value::Object(map)) if map.is_empty() => String::new(),
                Some(Value::Null) | None => String::new(),
                Some(value) => value.to_string(),
            };
            StreamBlock {
                kind: StreamBlockKind::ToolUse,
                tool_id: string_field(block, "id"),
                tool_name: string_field(block, "name").unwrap_or_default(),
                input_json,
                input_value: input,
                ..StreamBlock::default()
            }
        }
        _ => StreamBlock::default(),
    }
}

fn apply_stream_delta(block: &mut StreamBlock, delta: &Value) {
    match delta.get("type").and_then(Value::as_str) {
        Some("text_delta") => {
            if block.kind == StreamBlockKind::Other {
                block.kind = StreamBlockKind::Text;
            }
            if let Some(text) = delta.get("text").and_then(Value::as_str) {
                block.text.push_str(text);
            }
        }
        Some("input_json_delta") => {
            if block.kind == StreamBlockKind::Other {
                block.kind = StreamBlockKind::ToolUse;
            }
            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str) {
                block.input_json.push_str(partial);
            }
        }
        _ => {}
    }
}

fn finish_stream_blocks(blocks: BTreeMap<u64, StreamBlock>) -> (Option<String>, Vec<ToolCall>) {
    let mut texts = Vec::new();
    let mut tool_calls = Vec::new();

    for block in blocks.into_values() {
        match block.kind {
            StreamBlockKind::Text => texts.push(block.text),
            StreamBlockKind::ToolUse => {
                if block.tool_name.is_empty() {
                    continue;
                }
                tool_calls.push(ToolCall {
                    id: block.tool_id,
                    name: block.tool_name,
                    arguments: parse_tool_arguments(&block.input_json, block.input_value),
                });
            }
            StreamBlockKind::Other => {}
        }
    }

    (nonempty(texts.concat()), tool_calls)
}

fn parse_tool_arguments(input_json: &str, fallback: Option<Value>) -> Value {
    if input_json.is_empty() {
        return fallback.unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    }
    serde_json::from_str(input_json).unwrap_or_else(|_| Value::String(input_json.to_string()))
}

fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    if !usage.is_object() {
        return None;
    }
    let input_tokens = u64_field(usage, "input_tokens").unwrap_or(0);
    let output_tokens = u64_field(usage, "output_tokens").unwrap_or(0);
    let cached_input_tokens = u64_field(usage, "cache_read_input_tokens").unwrap_or(0);
    Some(finalize_usage(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        total_tokens: 0,
    }))
}

fn merge_usage(target: &mut TokenUsage, incoming: &TokenUsage) {
    if incoming.input_tokens > 0 {
        target.input_tokens = incoming.input_tokens;
    }
    if incoming.output_tokens > 0 {
        target.output_tokens = incoming.output_tokens;
    }
    if incoming.cached_input_tokens > 0 {
        target.cached_input_tokens = incoming.cached_input_tokens;
    }
}

fn finalize_usage(mut usage: TokenUsage) -> TokenUsage {
    usage.total_tokens = usage.input_tokens.saturating_add(usage.output_tokens);
    usage
}

fn sse_payload(event: &SseChunk) -> Option<Value> {
    let data = event.data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}

fn payload_json(body: &BodyPayload) -> Option<Value> {
    match body {
        BodyPayload::Json(value) => Some(value.clone()),
        BodyPayload::Text(text) => serde_json::from_str(text).ok(),
        BodyPayload::Empty | BodyPayload::Base64(_) => None,
    }
}

fn is_messages_path(path: &str) -> bool {
    let path = path.split('?').next().unwrap_or(path);
    let path = path.trim_end_matches('/');
    MESSAGES_PATHS
        .iter()
        .any(|endpoint| path == *endpoint || path.ends_with(endpoint))
}

fn host_is_anthropic(url: &str) -> bool {
    request_host(url).is_some_and(|host| host.eq_ignore_ascii_case("api.anthropic.com"))
}

fn request_host(url: &str) -> Option<&str> {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    let hostport = without_scheme.split(['/', '?', '#']).next()?;
    let hostport = hostport.rsplit('@').next()?;
    if hostport.starts_with('[') {
        return hostport
            .split(']')
            .next()
            .map(|host| host.trim_start_matches('['));
    }
    Some(hostport.split(':').next().unwrap_or(hostport))
}

fn has_header(headers: &BTreeMap<String, String>, name: &str) -> bool {
    headers.keys().any(|key| key.eq_ignore_ascii_case(name))
}

fn text_block_content(block: &Value) -> Option<&str> {
    match block {
        Value::String(text) => Some(text.as_str()),
        Value::Object(_) => {
            let kind = block.get("type").and_then(Value::as_str).unwrap_or("text");
            if kind == "text" {
                block.get("text").and_then(Value::as_str)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn block_index(payload: &Value) -> u64 {
    payload.get("index").and_then(Value::as_u64).unwrap_or(0)
}

fn nonempty(text: String) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(
        path: &str,
        url: &str,
        headers: BTreeMap<String, String>,
        body: Value,
    ) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: url.into(),
            path: path.into(),
            headers,
            body: BodyPayload::Json(body),
        }
    }

    fn json_response(body: Value) -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: BodyPayload::Json(body),
            sse_events: None,
        }
    }

    fn sse_response(events: Vec<SseChunk>) -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "text/event-stream".into())]),
            body: BodyPayload::Empty,
            sse_events: Some(events),
        }
    }

    fn sse(event: &str, data: Value) -> SseChunk {
        SseChunk {
            offset_ms: 0,
            event: Some(event.into()),
            data: data.to_string(),
            id: None,
        }
    }

    fn llm_step(semantic: Option<SemanticStep>) -> LlmStep {
        match semantic {
            Some(SemanticStep::LlmCall(step)) => step,
            other => panic!("expected LLM step, got {other:?}"),
        }
    }

    fn sample_request_body() -> Value {
        json!({
            "model": "messages-test-model",
            "max_tokens": 128,
            "system": "Answer concisely.",
            "messages": [
                {"role": "user", "content": "Weather in Paris?"}
            ],
            "tools": [
                {"name": "get_weather", "description": "Look up weather", "input_schema": {"type": "object"}}
            ]
        })
    }

    #[test]
    fn parser_reports_anthropic_provider() {
        assert_eq!(AnthropicParser.provider(), Provider::Anthropic);
    }

    #[test]
    fn matches_messages_paths_header_and_host() {
        let parser = AnthropicParser;
        let empty_headers = BTreeMap::new();
        let body = json!({"model": "messages-test-model"});

        assert!(parser.matches(&request(
            "/v1/messages",
            "https://example.test/v1/messages",
            empty_headers.clone(),
            body.clone(),
        )));
        assert!(parser.matches(&request(
            "/messages",
            "https://proxy.test/messages",
            empty_headers.clone(),
            body.clone(),
        )));
        assert!(parser.matches(&request(
            "/v1/messages?beta=true",
            "https://example.test/v1/messages?beta=true",
            empty_headers.clone(),
            body.clone(),
        )));
        assert!(parser.matches(&request(
            "/custom",
            "https://example.test/custom",
            BTreeMap::from([("Anthropic-Version".into(), "2023-06-01".into())]),
            body.clone(),
        )));
        assert!(parser.matches(&request(
            "/other",
            "https://api.anthropic.com/other",
            empty_headers.clone(),
            body.clone(),
        )));
        assert!(!parser.matches(&request(
            "/v1/chat/completions",
            "https://api.example.test/v1/chat/completions",
            empty_headers,
            body,
        )));
    }

    #[test]
    fn parses_non_streaming_text_and_tool_use() {
        let parser = AnthropicParser;
        let req = request(
            "/v1/messages",
            "https://api.anthropic.com/v1/messages",
            BTreeMap::from([("anthropic-version".into(), "2023-06-01".into())]),
            sample_request_body(),
        );
        let res = json_response(json!({
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "model": "messages-test-model",
            "content": [
                {"type": "text", "text": "Checking "},
                {"type": "text", "text": "the weather."},
                {
                    "type": "tool_use",
                    "id": "toolu_01",
                    "name": "get_weather",
                    "input": {"city": "Paris"}
                }
            ],
            "stop_reason": "tool_use",
            "usage": {
                "input_tokens": 42,
                "output_tokens": 17
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.provider, Provider::Anthropic);
        assert_eq!(step.model, "messages-test-model");
        assert_eq!(step.system_prompt.as_deref(), Some("Answer concisely."));
        assert_eq!(step.messages_count, 1);
        assert_eq!(step.tool_definitions, vec!["get_weather".to_string()]);
        assert_eq!(step.output_text.as_deref(), Some("Checking the weather."));
        assert_eq!(step.finish_reason.as_deref(), Some("tool_use"));
        assert!(!step.streaming);
        assert_eq!(
            step.tool_calls,
            vec![ToolCall {
                id: Some("toolu_01".into()),
                name: "get_weather".into(),
                arguments: json!({"city": "Paris"}),
            }]
        );
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 42);
        assert_eq!(usage.output_tokens, 17);
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.total_tokens, 59);
    }

    #[test]
    fn parses_system_prompt_from_text_blocks() {
        let parser = AnthropicParser;
        let req = request(
            "/v1/messages",
            "https://api.anthropic.com/v1/messages",
            BTreeMap::new(),
            json!({
                "model": "messages-test-model",
                "system": [
                    {"type": "text", "text": "Stay concise. "},
                    {"type": "text", "text": "Use metric units."}
                ],
                "messages": [
                    {"role": "user", "content": "Hello"},
                    {"role": "assistant", "content": "Hi"},
                    {"role": "user", "content": "Again"}
                ],
                "stream": false
            }),
        );
        let res = json_response(json!({
            "model": "messages-test-model",
            "content": [{"type": "text", "text": "Hello again."}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 12, "output_tokens": 3}
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(
            step.system_prompt.as_deref(),
            Some("Stay concise. Use metric units.")
        );
        assert_eq!(step.messages_count, 3);
        assert_eq!(step.output_text.as_deref(), Some("Hello again."));
        assert_eq!(step.finish_reason.as_deref(), Some("end_turn"));
    }

    #[test]
    fn maps_cache_read_input_tokens() {
        let parser = AnthropicParser;
        let req = request(
            "/messages",
            "https://gateway.test/messages",
            BTreeMap::new(),
            json!({
                "model": "messages-test-model",
                "messages": [{"role": "user", "content": "cached prompt"}]
            }),
        );
        let res = json_response(json!({
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 20,
                "cache_read_input_tokens": 80,
                "cache_creation_input_tokens": 0,
                "output_tokens": 5
            }
        }));

        let usage = llm_step(parser.parse(&req, &res)).usage.expect("usage");
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 5);
        assert_eq!(usage.cached_input_tokens, 80);
        assert_eq!(usage.total_tokens, 25);
    }

    #[test]
    fn reconstructs_streaming_text_response() {
        let parser = AnthropicParser;
        let req = request(
            "/v1/messages",
            "https://api.anthropic.com/v1/messages",
            BTreeMap::new(),
            json!({
                "model": "messages-test-model",
                "system": "Answer concisely.",
                "messages": [{"role": "user", "content": "Hi"}],
                "stream": true
            }),
        );
        let res = sse_response(vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_stream",
                        "type": "message",
                        "role": "assistant",
                        "model": "messages-test-model",
                        "content": [],
                        "usage": {"input_tokens": 11, "output_tokens": 1}
                    }
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "Hello"}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": " there"}
                }),
            ),
            sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 4}
                }),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.model, "messages-test-model");
        assert_eq!(step.output_text.as_deref(), Some("Hello there"));
        assert_eq!(step.finish_reason.as_deref(), Some("end_turn"));
        assert!(step.tool_calls.is_empty());
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.total_tokens, 15);
    }

    #[test]
    fn reconstructs_streamed_tool_call_json_deltas() {
        let parser = AnthropicParser;
        let req = request(
            "/v1/messages",
            "https://api.anthropic.com/v1/messages",
            BTreeMap::new(),
            json!({
                "model": "messages-test-model",
                "messages": [{"role": "user", "content": "Weather?"}],
                "tools": [{"name": "get_weather"}],
                "stream": true
            }),
        );
        let res = sse_response(vec![
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "model": "messages-test-model",
                        "usage": {
                            "input_tokens": 30,
                            "cache_read_input_tokens": 10,
                            "output_tokens": 1
                        }
                    }
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 0,
                    "content_block": {"type": "text", "text": ""}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "Looking that up."}
                }),
            ),
            sse(
                "content_block_start",
                json!({
                    "type": "content_block_start",
                    "index": 1,
                    "content_block": {
                        "type": "tool_use",
                        "id": "toolu_stream",
                        "name": "get_weather",
                        "input": {}
                    }
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "input_json_delta", "partial_json": "{\"city\":"}
                }),
            ),
            sse(
                "content_block_delta",
                json!({
                    "type": "content_block_delta",
                    "index": 1,
                    "delta": {"type": "input_json_delta", "partial_json": "\"Paris\"}"}
                }),
            ),
            sse(
                "message_delta",
                json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "tool_use"},
                    "usage": {"output_tokens": 18}
                }),
            ),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.output_text.as_deref(), Some("Looking that up."));
        assert_eq!(step.finish_reason.as_deref(), Some("tool_use"));
        assert_eq!(step.tool_definitions, vec!["get_weather".to_string()]);
        assert_eq!(
            step.tool_calls,
            vec![ToolCall {
                id: Some("toolu_stream".into()),
                name: "get_weather".into(),
                arguments: json!({"city": "Paris"}),
            }]
        );
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 30);
        assert_eq!(usage.cached_input_tokens, 10);
        assert_eq!(usage.output_tokens, 18);
        assert_eq!(usage.total_tokens, 48);
    }

    #[test]
    fn parse_returns_none_without_json_request_body() {
        let parser = AnthropicParser;
        let req = RecordedRequest {
            method: "POST".into(),
            url: "https://api.anthropic.com/v1/messages".into(),
            path: "/v1/messages".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        let res = json_response(json!({"content": []}));
        assert!(parser.parse(&req, &res).is_none());
    }

    #[test]
    fn parses_json_request_stored_as_text() {
        let parser = AnthropicParser;
        let req = RecordedRequest {
            method: "POST".into(),
            url: "https://api.anthropic.com/v1/messages".into(),
            path: "/v1/messages".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Text(
                json!({
                    "model": "messages-test-model",
                    "messages": [{"role": "user", "content": "Hi"}]
                })
                .to_string(),
            ),
        };
        let res = RecordedResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: BodyPayload::Text(
                json!({
                    "content": [{"type": "text", "text": "Hey"}],
                    "stop_reason": "end_turn",
                    "usage": {"input_tokens": 4, "output_tokens": 1}
                })
                .to_string(),
            ),
            sse_events: None,
        };

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.output_text.as_deref(), Some("Hey"));
        assert_eq!(step.usage.expect("usage").total_tokens, 5);
    }
}

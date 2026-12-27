//! Google Gemini `generateContent` protocol parser.

use serde_json::Value;

use crate::cassette::{
    BodyPayload, LlmStep, Provider, RecordedRequest, RecordedResponse, SemanticStep, ToolCall,
};
use crate::parsers::ProtocolParser;
use crate::pricing::TokenUsage;

const GEMINI_HOST: &str = "generativelanguage.googleapis.com";

/// Parses Google Gemini `generateContent` and `streamGenerateContent` traffic.
#[derive(Debug, Clone, Copy, Default)]
pub struct GeminiParser;

impl ProtocolParser for GeminiParser {
    fn provider(&self) -> Provider {
        Provider::Gemini
    }

    fn matches(&self, req: &RecordedRequest) -> bool {
        is_generate_content_path(&req.path)
            || is_generate_content_path(&req.url)
            || url_host(&req.url).is_some_and(|host| host.eq_ignore_ascii_case(GEMINI_HOST))
    }

    fn parse(&self, req: &RecordedRequest, res: &RecordedResponse) -> Option<SemanticStep> {
        let streaming = is_streaming_path(&req.path) || is_streaming_path(&req.url);
        let request_json = payload_json(&req.body);
        let model = model_from_path(&req.path)
            .or_else(|| model_from_path(&req.url))
            .unwrap_or_default();

        let system_prompt = request_json.as_ref().and_then(extract_system_prompt);
        let messages_count = request_json
            .as_ref()
            .and_then(|body| body.get("contents"))
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        let tool_definitions = request_json
            .as_ref()
            .map(extract_tool_definitions)
            .unwrap_or_default();

        let mut output = ParsedOutput::default();
        if let Some(events) = res.sse_events.as_ref().filter(|events| !events.is_empty()) {
            for event in events {
                apply_sse_data(&event.data, &mut output);
            }
        } else if let Some(body) = payload_json(&res.body) {
            apply_response_value(&body, &mut output);
        }

        Some(SemanticStep::LlmCall(LlmStep {
            provider: Provider::Gemini,
            model,
            system_prompt,
            messages_count,
            tool_definitions,
            tool_calls: output.tool_calls,
            output_text: nonempty(output.output_text),
            finish_reason: output.finish_reason,
            usage: output.usage,
            cost_usd: None,
            streaming,
        }))
    }
}

#[derive(Default)]
struct ParsedOutput {
    output_text: String,
    tool_calls: Vec<ToolCall>,
    finish_reason: Option<String>,
    usage: Option<TokenUsage>,
}

fn is_generate_content_path(value: &str) -> bool {
    value.contains(":generateContent") || value.contains(":streamGenerateContent")
}

fn is_streaming_path(value: &str) -> bool {
    value.contains(":streamGenerateContent")
}

fn url_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let host = hostport
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
        .map(|(host, _)| host)
        .unwrap_or(hostport);
    if host.is_empty() {
        None
    } else {
        Some(host)
    }
}

fn model_from_path(path: &str) -> Option<String> {
    let marker = "/models/";
    let start = path.find(marker)? + marker.len();
    let rest = &path[start..];
    let end = rest.find([':', '/', '?', '#']).unwrap_or(rest.len());
    let model = rest[..end].trim();
    if model.is_empty() {
        None
    } else {
        Some(model.to_string())
    }
}

fn payload_json(body: &BodyPayload) -> Option<Value> {
    match body {
        BodyPayload::Json(value) => Some(value.clone()),
        BodyPayload::Text(text) => serde_json::from_str(text).ok(),
        BodyPayload::Empty | BodyPayload::Base64(_) => None,
    }
}

fn extract_system_prompt(body: &Value) -> Option<String> {
    let instruction = field(body, "systemInstruction", "system_instruction")?;
    if let Some(text) = instruction.as_str() {
        return nonempty(text.to_string());
    }
    let parts = instruction.get("parts").and_then(Value::as_array)?;
    let mut text = String::new();
    for part in parts {
        if let Some(chunk) = part.get("text").and_then(Value::as_str) {
            text.push_str(chunk);
        }
    }
    nonempty(text)
}

fn extract_tool_definitions(body: &Value) -> Vec<String> {
    let Some(tools) = body.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };

    let mut names = Vec::new();
    for tool in tools {
        let declarations =
            field(tool, "functionDeclarations", "function_declarations").and_then(Value::as_array);
        let Some(declarations) = declarations else {
            continue;
        };
        for declaration in declarations {
            if let Some(name) = declaration.get("name").and_then(Value::as_str) {
                names.push(name.to_string());
            }
        }
    }
    names
}

fn apply_sse_data(data: &str, output: &mut ParsedOutput) {
    let trimmed = data.trim();
    if trimmed.is_empty() || trimmed == "[DONE]" {
        return;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        apply_response_value(&value, output);
    }
}

fn apply_response_value(value: &Value, output: &mut ParsedOutput) {
    if let Some(chunks) = value.as_array() {
        for chunk in chunks {
            apply_generate_content_chunk(chunk, output);
        }
        return;
    }
    apply_generate_content_chunk(value, output);
}

fn apply_generate_content_chunk(chunk: &Value, output: &mut ParsedOutput) {
    if let Some(candidate) = chunk
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first())
    {
        if let Some(parts) = candidate
            .get("content")
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array)
        {
            for part in parts {
                apply_part(part, output);
            }
        }
        if let Some(reason) =
            field(candidate, "finishReason", "finish_reason").and_then(Value::as_str)
        {
            if !reason.is_empty() {
                output.finish_reason = Some(reason.to_string());
            }
        }
    }

    if let Some(usage) = field(chunk, "usageMetadata", "usage_metadata") {
        if let Some(parsed) = parse_usage(usage) {
            output.usage = Some(parsed);
        }
    }
}

fn apply_part(part: &Value, output: &mut ParsedOutput) {
    if let Some(text) = part.get("text").and_then(Value::as_str) {
        output.output_text.push_str(text);
    }

    if let Some(function_call) = field(part, "functionCall", "function_call") {
        let name = function_call
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let arguments = function_call
            .get("args")
            .cloned()
            .or_else(|| function_call.get("arguments").cloned())
            .unwrap_or_else(|| Value::Object(Default::default()));
        output.tool_calls.push(ToolCall {
            id: function_call
                .get("id")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            name,
            arguments,
        });
    }
}

fn parse_usage(usage: &Value) -> Option<TokenUsage> {
    let input_tokens = u64_field(usage, "promptTokenCount", "prompt_token_count").unwrap_or(0);
    let output_tokens =
        u64_field(usage, "candidatesTokenCount", "candidates_token_count").unwrap_or(0);
    let cached_input_tokens = u64_field(
        usage,
        "cachedContentTokenCount",
        "cached_content_token_count",
    )
    .unwrap_or(0);
    let total_tokens = u64_field(usage, "totalTokenCount", "total_token_count")
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    let empty_object = usage
        .as_object()
        .map(|object| object.is_empty())
        .unwrap_or(true);
    if input_tokens == 0
        && output_tokens == 0
        && cached_input_tokens == 0
        && total_tokens == 0
        && empty_object
    {
        return None;
    }

    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        total_tokens,
    })
}

fn field<'a>(value: &'a Value, camel: &str, snake: &str) -> Option<&'a Value> {
    value.get(camel).or_else(|| value.get(snake))
}

fn u64_field(value: &Value, camel: &str, snake: &str) -> Option<u64> {
    field(value, camel, snake).and_then(Value::as_u64)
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
    use crate::cassette::SseChunk;
    use serde_json::json;
    use std::collections::BTreeMap;

    fn request(path: &str, body: Value) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://generativelanguage.googleapis.com{path}"),
            path: path.into(),
            headers: BTreeMap::new(),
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

    fn sse_response(events: Vec<&str>) -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "text/event-stream".into())]),
            body: BodyPayload::Empty,
            sse_events: Some(
                events
                    .into_iter()
                    .enumerate()
                    .map(|(index, data)| SseChunk {
                        offset_ms: index as u64 * 10,
                        event: None,
                        data: data.into(),
                        id: None,
                    })
                    .collect(),
            ),
        }
    }

    fn llm_step(step: Option<SemanticStep>) -> LlmStep {
        match step {
            Some(SemanticStep::LlmCall(step)) => step,
            other => panic!("expected LLM step, got {other:?}"),
        }
    }

    #[test]
    fn default_parser_is_available() {
        let parser = GeminiParser;
        assert_eq!(parser.provider(), Provider::Gemini);
    }

    #[test]
    fn matches_generate_content_paths_and_gemini_host() {
        let parser = GeminiParser;
        let generate = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({"contents": []}),
        );
        assert!(parser.matches(&generate));

        let stream = request(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            json!({"contents": []}),
        );
        assert!(parser.matches(&stream));

        let host_only = RecordedRequest {
            method: "GET".into(),
            url: "https://generativelanguage.googleapis.com/v1beta/models".into(),
            path: "/v1beta/models".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        assert!(parser.matches(&host_only));

        let unrelated = RecordedRequest {
            method: "POST".into(),
            url: "https://api.example.test/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        assert!(!parser.matches(&unrelated));
    }

    #[test]
    fn parses_non_streaming_text_response() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({
                "contents": [
                    {"role": "user", "parts": [{"text": "Hello"}]},
                    {"role": "model", "parts": [{"text": "Hi"}]},
                    {"role": "user", "parts": [{"text": "How are you?"}]}
                ]
            }),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {
                    "role": "model",
                    "parts": [{"text": "I am "}, {"text": "well."}]
                },
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 12,
                "candidatesTokenCount": 4,
                "totalTokenCount": 16
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.provider, Provider::Gemini);
        assert_eq!(step.model, "gemini-2.5-pro");
        assert_eq!(step.messages_count, 3);
        assert_eq!(step.output_text.as_deref(), Some("I am well."));
        assert_eq!(step.finish_reason.as_deref(), Some("STOP"));
        assert!(!step.streaming);
        assert!(step.tool_calls.is_empty());
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.total_tokens, 16);
    }

    #[test]
    fn parses_function_calls_from_response_parts() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.0-flash:generateContent",
            json!({
                "contents": [{"role": "user", "parts": [{"text": "Weather?"}]}],
                "tools": [{
                    "functionDeclarations": [
                        {"name": "get_weather"},
                        {"name": "get_forecast"}
                    ]
                }]
            }),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "functionCall": {
                            "name": "get_weather",
                            "args": {"city": "Paris"}
                        }
                    }]
                },
                "finishReason": "STOP"
            }]
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.tool_definitions, vec!["get_weather", "get_forecast"]);
        assert_eq!(step.tool_calls.len(), 1);
        assert_eq!(step.tool_calls[0].name, "get_weather");
        assert_eq!(step.tool_calls[0].arguments, json!({"city": "Paris"}));
        assert_eq!(step.output_text, None);
    }

    #[test]
    fn parses_snake_case_tool_declarations_and_function_call() {
        let parser = GeminiParser;
        let req = request(
            "/v1/models/gemini-1.5-flash:generateContent",
            json!({
                "contents": [{"role": "user", "parts": [{"text": "Lookup"}]}],
                "tools": [{
                    "function_declarations": [{"name": "lookup"}]
                }]
            }),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {
                    "parts": [{
                        "function_call": {
                            "name": "lookup",
                            "args": {"q": "flightrec"}
                        }
                    }]
                },
                "finish_reason": "STOP"
            }]
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.model, "gemini-1.5-flash");
        assert_eq!(step.tool_definitions, vec!["lookup"]);
        assert_eq!(step.tool_calls[0].name, "lookup");
        assert_eq!(step.tool_calls[0].arguments, json!({"q": "flightrec"}));
        assert_eq!(step.finish_reason.as_deref(), Some("STOP"));
    }

    #[test]
    fn extracts_system_instruction_text_parts() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({
                "systemInstruction": {
                    "parts": [
                        {"text": "You are a helpful "},
                        {"text": "guide."}
                    ]
                },
                "contents": [{"role": "user", "parts": [{"text": "Hi"}]}]
            }),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {"parts": [{"text": "Hello"}]},
                "finishReason": "STOP"
            }]
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(
            step.system_prompt.as_deref(),
            Some("You are a helpful guide.")
        );
        assert_eq!(step.messages_count, 1);
    }

    #[test]
    fn extracts_snake_case_system_instruction() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({
                "system_instruction": {
                    "parts": [{"text": "Stay concise."}]
                },
                "contents": [{"role": "user", "parts": [{"text": "Hi"}]}]
            }),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {"parts": [{"text": "Ok"}]},
                "finishReason": "STOP"
            }]
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.system_prompt.as_deref(), Some("Stay concise."));
    }

    #[test]
    fn records_cached_content_token_count() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({"contents": [{"role": "user", "parts": [{"text": "Hi"}]}]}),
        );
        let res = json_response(json!({
            "candidates": [{
                "content": {"parts": [{"text": "Hello"}]},
                "finishReason": "STOP"
            }],
            "usageMetadata": {
                "promptTokenCount": 100,
                "candidatesTokenCount": 8,
                "cachedContentTokenCount": 64,
                "totalTokenCount": 108
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 8);
        assert_eq!(usage.cached_input_tokens, 64);
        assert_eq!(usage.total_tokens, 108);
    }

    #[test]
    fn parses_stream_generate_content_sse() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:streamGenerateContent",
            json!({
                "systemInstruction": {"parts": [{"text": "Be brief."}]},
                "contents": [{"role": "user", "parts": [{"text": "Count"}]}],
                "tools": [{"functionDeclarations": [{"name": "next_number"}]}]
            }),
        );
        let res = sse_response(vec![
            r#"{"candidates":[{"content":{"parts":[{"text":"One, "}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"two"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"name":"next_number","args":{"n":3}}}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":"."}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":20,"candidatesTokenCount":6,"cachedContentTokenCount":5,"totalTokenCount":26}}"#,
            "[DONE]",
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.model, "gemini-2.5-pro");
        assert_eq!(step.system_prompt.as_deref(), Some("Be brief."));
        assert_eq!(step.tool_definitions, vec!["next_number"]);
        assert_eq!(step.output_text.as_deref(), Some("One, two."));
        assert_eq!(step.tool_calls.len(), 1);
        assert_eq!(step.tool_calls[0].name, "next_number");
        assert_eq!(step.tool_calls[0].arguments, json!({"n": 3}));
        assert_eq!(step.finish_reason.as_deref(), Some("STOP"));
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 6);
        assert_eq!(usage.cached_input_tokens, 5);
        assert_eq!(usage.total_tokens, 26);
    }

    #[test]
    fn generate_content_path_is_not_treated_as_streaming() {
        let parser = GeminiParser;
        let req = request(
            "/v1beta/models/gemini-2.5-pro:generateContent",
            json!({"contents": []}),
        );
        let res = json_response(json!({"candidates": []}));
        let step = llm_step(parser.parse(&req, &res));
        assert!(!step.streaming);
    }
}

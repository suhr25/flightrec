//! OpenAI Chat Completions and Responses API protocol parser.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::cassette::{
    BodyPayload, LlmStep, Provider, RecordedRequest, RecordedResponse, SemanticStep, SseChunk,
    ToolCall,
};
use crate::parsers::ProtocolParser;
use crate::pricing::TokenUsage;

/// Parser for OpenAI Chat Completions (`/v1/chat/completions`) and Responses
/// (`/v1/responses`) traffic, including compatible hosts and request shapes.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenAiParser;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenAiApi {
    ChatCompletions,
    Responses,
}

impl ProtocolParser for OpenAiParser {
    fn provider(&self) -> Provider {
        Provider::OpenAi
    }

    fn matches(&self, req: &RecordedRequest) -> bool {
        let path = request_path(req);
        if is_chat_completions_path(&path) || is_responses_path(&path) {
            return true;
        }
        if host_is_openai(&req.url) {
            return true;
        }
        request_shape_matches(req)
    }

    fn parse(&self, req: &RecordedRequest, res: &RecordedResponse) -> Option<SemanticStep> {
        let request_json = payload_json(&req.body)?;
        let api = detect_api(req, &request_json)?;
        let streaming = request_streams(&request_json) || has_sse_events(res);

        let mut step = match api {
            OpenAiApi::ChatCompletions => parse_chat_request(&request_json),
            OpenAiApi::Responses => parse_responses_request(&request_json),
        };
        step.streaming = streaming;

        match api {
            OpenAiApi::ChatCompletions => apply_chat_response(&mut step, res),
            OpenAiApi::Responses => apply_responses_response(&mut step, res),
        }

        Some(SemanticStep::LlmCall(step))
    }
}

fn parse_chat_request(body: &Value) -> LlmStep {
    let messages = body.get("messages").and_then(Value::as_array);
    LlmStep {
        provider: Provider::OpenAi,
        model: string_field(body, "model").unwrap_or_default(),
        system_prompt: messages.and_then(|items| first_system_prompt(items)),
        messages_count: messages.map(Vec::len).unwrap_or(0),
        tool_definitions: tool_names(body.get("tools")),
        tool_calls: Vec::new(),
        output_text: None,
        finish_reason: None,
        usage: None,
        cost_usd: None,
        streaming: false,
    }
}

fn parse_responses_request(body: &Value) -> LlmStep {
    LlmStep {
        provider: Provider::OpenAi,
        model: string_field(body, "model").unwrap_or_default(),
        system_prompt: instructions_text(body.get("instructions")),
        messages_count: input_count(body.get("input")),
        tool_definitions: tool_names(body.get("tools")),
        tool_calls: Vec::new(),
        output_text: None,
        finish_reason: None,
        usage: None,
        cost_usd: None,
        streaming: false,
    }
}

fn apply_chat_response(step: &mut LlmStep, res: &RecordedResponse) {
    if let Some(events) = res.sse_events.as_ref().filter(|events| !events.is_empty()) {
        apply_chat_stream(step, events);
        return;
    }
    let Some(body) = payload_json(&res.body) else {
        return;
    };
    apply_chat_json(step, &body);
}

fn apply_responses_response(step: &mut LlmStep, res: &RecordedResponse) {
    if let Some(events) = res.sse_events.as_ref().filter(|events| !events.is_empty()) {
        apply_responses_stream(step, events);
        return;
    }
    let Some(body) = payload_json(&res.body) else {
        return;
    };
    apply_responses_json(step, &body);
}

fn apply_chat_json(step: &mut LlmStep, body: &Value) {
    if let Some(choice) = body
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
    {
        if let Some(message) = choice.get("message") {
            step.output_text = text_from_content(message.get("content"));
            step.tool_calls = parse_chat_tool_calls(message.get("tool_calls"));
        }
        step.finish_reason = string_field(choice, "finish_reason");
    }
    if let Some(usage) = parse_chat_usage(body.get("usage")) {
        step.usage = Some(usage);
    }
}

fn apply_responses_json(step: &mut LlmStep, body: &Value) {
    let (output_text, tool_calls) = parse_responses_output(body);
    if output_text.is_some() {
        step.output_text = output_text;
    } else if let Some(text) = string_field(body, "output_text") {
        step.output_text = Some(text);
    }
    if !tool_calls.is_empty() {
        step.tool_calls = tool_calls;
    }
    if let Some(status) = string_field(body, "status") {
        step.finish_reason = Some(status);
    }
    if let Some(usage) = parse_responses_usage(body.get("usage")) {
        step.usage = Some(usage);
    }
}

fn apply_chat_stream(step: &mut LlmStep, events: &[SseChunk]) {
    let mut output = String::new();
    let mut saw_text = false;
    let mut tool_calls: BTreeMap<u64, PartialToolCall> = BTreeMap::new();
    let mut finish_reason = None;
    let mut usage = None;

    for event in events {
        let Some(chunk) = sse_json(event) else {
            continue;
        };
        if let Some(choice) = chunk
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|choices| choices.first())
        {
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = delta_text(delta.get("content")) {
                    output.push_str(&text);
                    saw_text = true;
                }
                accumulate_chat_tool_deltas(&mut tool_calls, delta.get("tool_calls"));
            }
            if let Some(reason) = string_field(choice, "finish_reason") {
                finish_reason = Some(reason);
            }
        }
        if let Some(parsed) = parse_chat_usage(chunk.get("usage")) {
            usage = Some(parsed);
        }
    }

    if saw_text {
        step.output_text = Some(output);
    }
    step.tool_calls = finish_partial_tool_calls(tool_calls);
    step.finish_reason = finish_reason;
    step.usage = usage;
}

fn apply_responses_stream(step: &mut LlmStep, events: &[SseChunk]) {
    let mut output = String::new();
    let mut saw_text = false;
    let mut tool_calls: BTreeMap<String, PartialToolCall> = BTreeMap::new();
    let mut usage = None;
    let mut completed: Option<Value> = None;

    for event in events {
        let Some(chunk) = sse_json(event) else {
            continue;
        };
        let event_type = event
            .event
            .as_deref()
            .or_else(|| chunk.get("type").and_then(Value::as_str))
            .unwrap_or("");

        match event_type {
            "response.output_text.delta" => {
                if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                    output.push_str(delta);
                    saw_text = true;
                }
            }
            "response.output_text.done" => {
                if let Some(text) = chunk.get("text").and_then(Value::as_str) {
                    if !saw_text {
                        output.push_str(text);
                        saw_text = true;
                    }
                }
            }
            "response.output_item.added" | "response.output_item.done" => {
                if let Some(item) = chunk.get("item") {
                    remember_responses_item(&mut tool_calls, item);
                    if item.get("type").and_then(Value::as_str) == Some("message") && !saw_text {
                        if let Some(text) = message_item_text(item) {
                            output.push_str(&text);
                            saw_text = true;
                        }
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let key = function_call_key(&chunk);
                let entry = tool_calls.entry(key).or_default();
                if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                    entry.arguments.push_str(delta);
                }
            }
            "response.function_call_arguments.done" => {
                let key = function_call_key(&chunk);
                let entry = tool_calls.entry(key).or_default();
                if let Some(arguments) = chunk.get("arguments").and_then(Value::as_str) {
                    entry.arguments = arguments.to_string();
                }
                if let Some(name) = string_field(&chunk, "name") {
                    entry.name = name;
                }
            }
            "response.completed" | "response.failed" | "response.incomplete" => {
                if let Some(response) = chunk.get("response") {
                    completed = Some(response.clone());
                } else {
                    completed = Some(chunk.clone());
                }
            }
            _ => {
                if let Some(delta) = chunk.get("delta").and_then(Value::as_str) {
                    if chunk.get("type").and_then(Value::as_str)
                        == Some("response.output_text.delta")
                    {
                        output.push_str(delta);
                        saw_text = true;
                    }
                }
            }
        }

        if let Some(parsed) = parse_responses_usage(chunk.get("usage")) {
            usage = Some(parsed);
        }
    }

    if let Some(response) = completed.as_ref() {
        apply_responses_json(step, response);
        if step.output_text.is_none() && saw_text {
            step.output_text = Some(output);
        }
        if step.tool_calls.is_empty() {
            step.tool_calls = finish_partial_tool_calls_by_key(tool_calls);
        }
        if step.usage.is_none() {
            step.usage = usage;
        }
        return;
    }

    if saw_text {
        step.output_text = Some(output);
    }
    step.tool_calls = finish_partial_tool_calls_by_key(tool_calls);
    step.usage = usage;
}

#[derive(Debug, Default)]
struct PartialToolCall {
    id: Option<String>,
    name: String,
    arguments: String,
}

fn accumulate_chat_tool_deltas(
    tool_calls: &mut BTreeMap<u64, PartialToolCall>,
    deltas: Option<&Value>,
) {
    let Some(items) = deltas.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let index = item.get("index").and_then(Value::as_u64).unwrap_or(0);
        let entry = tool_calls.entry(index).or_default();
        if let Some(id) = string_field(item, "id") {
            entry.id = Some(id);
        }
        if let Some(function) = item.get("function") {
            if let Some(name) = string_field(function, "name") {
                entry.name = name;
            }
            if let Some(arguments) = function.get("arguments").and_then(Value::as_str) {
                entry.arguments.push_str(arguments);
            }
        } else if let Some(name) = string_field(item, "name") {
            entry.name = name;
        }
    }
}

fn remember_responses_item(tool_calls: &mut BTreeMap<String, PartialToolCall>, item: &Value) {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return;
    }
    let key = item
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| item.get("call_id").and_then(Value::as_str))
        .unwrap_or("function_call")
        .to_string();
    let entry = tool_calls.entry(key).or_default();
    if let Some(id) = string_field(item, "call_id").or_else(|| string_field(item, "id")) {
        entry.id = Some(id);
    }
    if let Some(name) = string_field(item, "name") {
        entry.name = name;
    }
    if let Some(arguments) = item.get("arguments").and_then(Value::as_str) {
        if !arguments.is_empty() {
            entry.arguments = arguments.to_string();
        }
    }
}

fn finish_partial_tool_calls(tool_calls: BTreeMap<u64, PartialToolCall>) -> Vec<ToolCall> {
    tool_calls
        .into_values()
        .filter(|call| !call.name.is_empty() || !call.arguments.is_empty() || call.id.is_some())
        .map(partial_to_tool_call)
        .collect()
}

fn finish_partial_tool_calls_by_key(
    tool_calls: BTreeMap<String, PartialToolCall>,
) -> Vec<ToolCall> {
    tool_calls
        .into_values()
        .filter(|call| !call.name.is_empty() || !call.arguments.is_empty() || call.id.is_some())
        .map(partial_to_tool_call)
        .collect()
}

fn partial_to_tool_call(call: PartialToolCall) -> ToolCall {
    ToolCall {
        id: call.id,
        name: call.name,
        arguments: parse_arguments(Some(&Value::String(call.arguments))),
    }
}

fn parse_chat_tool_calls(value: Option<&Value>) -> Vec<ToolCall> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let function = item.get("function").unwrap_or(item);
            let name = string_field(function, "name").or_else(|| string_field(item, "name"))?;
            Some(ToolCall {
                id: string_field(item, "id").or_else(|| string_field(item, "call_id")),
                name,
                arguments: parse_arguments(
                    function.get("arguments").or_else(|| item.get("arguments")),
                ),
            })
        })
        .collect()
}

fn parse_responses_output(body: &Value) -> (Option<String>, Vec<ToolCall>) {
    let Some(items) = body.get("output").and_then(Value::as_array) else {
        return (None, Vec::new());
    };

    let mut texts = Vec::new();
    let mut tool_calls = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("message") => {
                if let Some(text) = message_item_text(item) {
                    texts.push(text);
                }
            }
            Some("function_call") => {
                if let Some(name) = string_field(item, "name") {
                    tool_calls.push(ToolCall {
                        id: string_field(item, "call_id").or_else(|| string_field(item, "id")),
                        name,
                        arguments: parse_arguments(item.get("arguments")),
                    });
                }
            }
            _ => {}
        }
    }

    let output_text = if texts.is_empty() {
        None
    } else {
        Some(texts.join(""))
    };
    (output_text, tool_calls)
}

fn message_item_text(item: &Value) -> Option<String> {
    if let Some(text) = text_from_content(item.get("content")) {
        return Some(text);
    }
    string_field(item, "text")
}

fn parse_arguments(value: Option<&Value>) -> Value {
    match value {
        Some(Value::String(raw)) => {
            serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.clone()))
        }
        Some(other) => other.clone(),
        None => Value::Null,
    }
}

fn parse_chat_usage(value: Option<&Value>) -> Option<TokenUsage> {
    let usage = value?;
    if !usage.is_object() {
        return None;
    }
    let input_tokens = json_u64(usage.get("prompt_tokens")).unwrap_or(0);
    let output_tokens = json_u64(usage.get("completion_tokens")).unwrap_or(0);
    let cached_input_tokens = usage
        .get("prompt_tokens_details")
        .and_then(|details| json_u64(details.get("cached_tokens")))
        .unwrap_or(0);
    let total_tokens =
        json_u64(usage.get("total_tokens")).unwrap_or(input_tokens.saturating_add(output_tokens));
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        total_tokens,
    })
}

fn parse_responses_usage(value: Option<&Value>) -> Option<TokenUsage> {
    let usage = value?;
    if !usage.is_object() {
        return None;
    }
    let input_tokens = json_u64(usage.get("input_tokens")).unwrap_or(0);
    let output_tokens = json_u64(usage.get("output_tokens")).unwrap_or(0);
    let cached_input_tokens = usage
        .get("input_tokens_details")
        .and_then(|details| json_u64(details.get("cached_tokens")))
        .unwrap_or(0);
    let total_tokens =
        json_u64(usage.get("total_tokens")).unwrap_or(input_tokens.saturating_add(output_tokens));
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cached_input_tokens,
        total_tokens,
    })
}

fn first_system_prompt(messages: &[Value]) -> Option<String> {
    messages.iter().find_map(|message| {
        let role = message.get("role").and_then(Value::as_str)?;
        if role == "system" || role == "developer" {
            text_from_content(message.get("content"))
        } else {
            None
        }
    })
}

fn instructions_text(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(other) => text_from_content(Some(other)),
        None => None,
    }
}

fn input_count(value: Option<&Value>) -> usize {
    match value {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Null) | None => 0,
        Some(_) => 1,
    }
}

fn tool_names(value: Option<&Value>) -> Vec<String> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.get("function")
                .and_then(|function| string_field(function, "name"))
                .or_else(|| string_field(item, "name"))
        })
        .collect()
}

fn text_from_content(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => {
            let mut out = String::new();
            for part in parts {
                if let Some(text) = part.as_str() {
                    out.push_str(text);
                    continue;
                }
                let part_type = part.get("type").and_then(Value::as_str).unwrap_or("text");
                if matches!(part_type, "text" | "output_text" | "input_text") {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    }
                }
            }
            if out.is_empty() {
                None
            } else {
                Some(out)
            }
        }
        Value::Null => None,
        _ => None,
    }
}

fn delta_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(text) => Some(text.clone()),
        other => text_from_content(Some(other)),
    }
}

fn detect_api(req: &RecordedRequest, body: &Value) -> Option<OpenAiApi> {
    let path = request_path(req);
    if is_responses_path(&path) {
        return Some(OpenAiApi::Responses);
    }
    if is_chat_completions_path(&path) {
        return Some(OpenAiApi::ChatCompletions);
    }
    if body.get("messages").is_some_and(Value::is_array) {
        return Some(OpenAiApi::ChatCompletions);
    }
    if body.get("input").is_some() {
        return Some(OpenAiApi::Responses);
    }
    None
}

fn request_shape_matches(req: &RecordedRequest) -> bool {
    let path = request_path(req);
    if is_anthropic_messages_path(&path) || host_is_anthropic(&req.url) {
        return false;
    }
    let Some(body) = payload_json(&req.body) else {
        return false;
    };
    let Some(obj) = body.as_object() else {
        return false;
    };
    if obj.get("messages").is_some_and(Value::is_array) && obj.contains_key("model") {
        return true;
    }
    obj.contains_key("input") && obj.contains_key("model") && !obj.contains_key("messages")
}

fn request_streams(body: &Value) -> bool {
    body.get("stream").and_then(Value::as_bool).unwrap_or(false)
}

fn has_sse_events(res: &RecordedResponse) -> bool {
    res.sse_events
        .as_ref()
        .is_some_and(|events| !events.is_empty())
}

fn payload_json(body: &BodyPayload) -> Option<Value> {
    match body {
        BodyPayload::Json(value) => Some(value.clone()),
        BodyPayload::Text(text) => serde_json::from_str(text).ok(),
        BodyPayload::Empty | BodyPayload::Base64(_) => None,
    }
}

fn sse_json(event: &SseChunk) -> Option<Value> {
    let data = event.data.trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    serde_json::from_str(data).ok()
}

fn request_path(req: &RecordedRequest) -> String {
    let raw = if req.path.is_empty() {
        url_path(&req.url)
    } else {
        req.path.as_str()
    };
    strip_query(raw).to_string()
}

fn url_path(url: &str) -> &str {
    let without_scheme = url.split("://").nth(1).unwrap_or(url);
    without_scheme
        .find('/')
        .map(|idx| &without_scheme[idx..])
        .unwrap_or("/")
}

fn strip_query(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

fn is_chat_completions_path(path: &str) -> bool {
    path.ends_with("/chat/completions") || path == "/chat/completions"
}

fn is_responses_path(path: &str) -> bool {
    path.ends_with("/responses") || path == "/responses"
}

fn is_anthropic_messages_path(path: &str) -> bool {
    path.ends_with("/messages") || path.contains("/messages/")
}

fn host_is_openai(url: &str) -> bool {
    url_host(url).is_some_and(|host| host == "api.openai.com" || host.ends_with(".openai.com"))
}

fn host_is_anthropic(url: &str) -> bool {
    url_host(url)
        .is_some_and(|host| host == "api.anthropic.com" || host.ends_with(".anthropic.com"))
}

fn url_host(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let hostport = rest.split('/').next()?;
    let hostport = hostport.rsplit('@').next()?;
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        hostport.split(':').next()?
    };
    if host.is_empty() {
        None
    } else {
        Some(host.to_ascii_lowercase())
    }
}

fn function_call_key(chunk: &Value) -> String {
    chunk
        .get("item_id")
        .and_then(Value::as_str)
        .or_else(|| chunk.get("call_id").and_then(Value::as_str))
        .unwrap_or("function_call")
        .to_string()
}

fn string_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(ToOwned::to_owned)
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|n| u64::try_from(n).ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cassette::SseChunk;
    use serde_json::json;

    fn request(path: &str, body: Value) -> RecordedRequest {
        RecordedRequest {
            method: "POST".into(),
            url: format!("https://api.openai.com{path}"),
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

    fn sse_response(events: Vec<SseChunk>) -> RecordedResponse {
        RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "text/event-stream".into())]),
            body: BodyPayload::Empty,
            sse_events: Some(events),
        }
    }

    fn sse(data: &str) -> SseChunk {
        SseChunk {
            offset_ms: 0,
            event: None,
            data: data.into(),
            id: None,
        }
    }

    fn sse_event(event: &str, data: &str) -> SseChunk {
        SseChunk {
            offset_ms: 0,
            event: Some(event.into()),
            data: data.into(),
            id: None,
        }
    }

    fn llm_step(semantic: Option<SemanticStep>) -> LlmStep {
        match semantic {
            Some(SemanticStep::LlmCall(step)) => step,
            other => panic!("expected LLM step, got {other:?}"),
        }
    }

    #[test]
    fn matches_openai_endpoints_hosts_and_shapes() {
        let parser = OpenAiParser;
        assert!(parser.matches(&request(
            "/v1/chat/completions",
            json!({"model": "gpt-4o", "messages": []})
        )));
        assert!(parser.matches(&request(
            "/chat/completions",
            json!({"model": "gpt-4o", "messages": []})
        )));
        assert!(parser.matches(&request(
            "/v1/responses",
            json!({"model": "gpt-4o", "input": "hi"})
        )));
        assert!(parser.matches(&request(
            "/responses",
            json!({"model": "gpt-4o", "input": "hi"})
        )));

        let hosted = RecordedRequest {
            method: "POST".into(),
            url: "https://api.openai.com/v1/models".into(),
            path: "/v1/models".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        assert!(parser.matches(&hosted));

        let shaped = RecordedRequest {
            method: "POST".into(),
            url: "https://llm.example.test/openai/v1/chat/completions".into(),
            path: "/openai/v1/chat/completions".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(json!({
                "model": "gpt-4o-mini",
                "messages": [{"role": "user", "content": "hello"}]
            })),
        };
        assert!(parser.matches(&shaped));

        let unrelated = RecordedRequest {
            method: "GET".into(),
            url: "https://example.test/health".into(),
            path: "/health".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        assert!(!parser.matches(&unrelated));

        let anthropic = RecordedRequest {
            method: "POST".into(),
            url: "https://api.anthropic.com/v1/messages".into(),
            path: "/v1/messages".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Json(json!({
                "model": "model-a",
                "messages": [{"role": "user", "content": "hello"}],
                "max_tokens": 16
            })),
        };
        assert!(!parser.matches(&anthropic));
    }

    #[test]
    fn parse_chat_completions_text_response() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o",
                "messages": [
                    {"role": "system", "content": "You are concise."},
                    {"role": "user", "content": "Say hi"}
                ],
                "tools": [{
                    "type": "function",
                    "function": {"name": "lookup", "parameters": {"type": "object"}}
                }],
                "stream": false
            }),
        );
        let res = json_response(json!({
            "choices": [{
                "message": {"role": "assistant", "content": "Hi there"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 12,
                "completion_tokens": 4,
                "total_tokens": 16
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(parser.provider(), Provider::OpenAi);
        assert_eq!(step.provider, Provider::OpenAi);
        assert_eq!(step.model, "gpt-4o");
        assert_eq!(step.system_prompt.as_deref(), Some("You are concise."));
        assert_eq!(step.messages_count, 2);
        assert_eq!(step.tool_definitions, vec!["lookup".to_string()]);
        assert_eq!(step.output_text.as_deref(), Some("Hi there"));
        assert_eq!(step.finish_reason.as_deref(), Some("stop"));
        assert!(!step.streaming);
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 4);
        assert_eq!(usage.cached_input_tokens, 0);
        assert_eq!(usage.total_tokens, 16);
    }

    #[test]
    fn parse_chat_completions_developer_prompt_and_cached_tokens() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o-mini",
                "messages": [
                    {"role": "developer", "content": [{"type": "text", "text": "Stay brief."}]},
                    {"role": "user", "content": "Ping"}
                ]
            }),
        );
        let res = json_response(json!({
            "choices": [{
                "message": {
                    "content": [{"type": "text", "text": "Pong"}]
                },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 20,
                "completion_tokens": 2,
                "total_tokens": 22,
                "prompt_tokens_details": {"cached_tokens": 8}
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.system_prompt.as_deref(), Some("Stay brief."));
        assert_eq!(step.output_text.as_deref(), Some("Pong"));
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 20);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cached_input_tokens, 8);
        assert_eq!(usage.total_tokens, 22);
    }

    #[test]
    fn parse_chat_completions_tool_calls_and_argument_fallback() {
        let parser = OpenAiParser;
        let req = request(
            "/chat/completions",
            json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Weather?"}],
                "tools": [{
                    "type": "function",
                    "function": {"name": "get_weather"}
                }]
            }),
        );
        let res = json_response(json!({
            "choices": [{
                "message": {
                    "content": null,
                    "tool_calls": [
                        {
                            "id": "call_1",
                            "type": "function",
                            "function": {
                                "name": "get_weather",
                                "arguments": "{\"city\":\"Paris\"}"
                            }
                        },
                        {
                            "id": "call_2",
                            "type": "function",
                            "function": {
                                "name": "get_weather",
                                "arguments": "not-json"
                            }
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 6,
                "total_tokens": 15
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.output_text, None);
        assert_eq!(step.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(step.tool_calls.len(), 2);
        assert_eq!(step.tool_calls[0].id.as_deref(), Some("call_1"));
        assert_eq!(step.tool_calls[0].name, "get_weather");
        assert_eq!(step.tool_calls[0].arguments, json!({"city": "Paris"}));
        assert_eq!(
            step.tool_calls[1].arguments,
            Value::String("not-json".into())
        );
    }

    #[test]
    fn parse_chat_completions_streaming_text_and_usage() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Hello"}],
                "stream": true
            }),
        );
        let res = sse_response(vec![
            sse(
                r#"{"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}]}"#,
            ),
            sse(r#"{"choices":[{"delta":{"content":"Hel"},"finish_reason":null}]}"#),
            sse(r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":null}]}"#),
            sse(r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#),
            sse(
                r#"{"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":2,"total_tokens":7,"prompt_tokens_details":{"cached_tokens":1}}}"#,
            ),
            sse("[DONE]"),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.output_text.as_deref(), Some("Hello"));
        assert_eq!(step.finish_reason.as_deref(), Some("stop"));
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 5);
        assert_eq!(usage.output_tokens, 2);
        assert_eq!(usage.cached_input_tokens, 1);
        assert_eq!(usage.total_tokens, 7);
    }

    #[test]
    fn parse_chat_completions_streamed_tool_calls() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/chat/completions",
            json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "Lookup"}],
                "stream": true,
                "tools": [{"type": "function", "function": {"name": "lookup"}}]
            }),
        );
        let res = sse_response(vec![
            sse(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","type":"function","function":{"name":"lookup","arguments":""}}]}}]}"#,
            ),
            sse(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"q\":"}}]}}]}"#,
            ),
            sse(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"abc\"}"}}]}}]}"#,
            ),
            sse(
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_10","function":{"name":"lookup","arguments":"oops"}}]}}]}"#,
            ),
            sse(r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#),
            sse("[DONE]"),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(step.tool_calls.len(), 2);
        assert_eq!(step.tool_calls[0].id.as_deref(), Some("call_9"));
        assert_eq!(step.tool_calls[0].name, "lookup");
        assert_eq!(step.tool_calls[0].arguments, json!({"q": "abc"}));
        assert_eq!(step.tool_calls[1].id.as_deref(), Some("call_10"));
        assert_eq!(step.tool_calls[1].arguments, Value::String("oops".into()));
    }

    #[test]
    fn parse_responses_text_and_usage() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/responses",
            json!({
                "model": "gpt-4.1",
                "instructions": "Answer in one word.",
                "input": [
                    {"role": "user", "content": "Capital of France?"}
                ],
                "tools": [{"type": "function", "name": "lookup"}],
                "stream": false
            }),
        );
        let res = json_response(json!({
            "status": "completed",
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Paris"}]
            }],
            "usage": {
                "input_tokens": 11,
                "output_tokens": 1,
                "total_tokens": 12,
                "input_tokens_details": {"cached_tokens": 3}
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.model, "gpt-4.1");
        assert_eq!(step.system_prompt.as_deref(), Some("Answer in one word."));
        assert_eq!(step.messages_count, 1);
        assert_eq!(step.tool_definitions, vec!["lookup".to_string()]);
        assert_eq!(step.output_text.as_deref(), Some("Paris"));
        assert_eq!(step.finish_reason.as_deref(), Some("completed"));
        assert!(!step.streaming);
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 11);
        assert_eq!(usage.output_tokens, 1);
        assert_eq!(usage.cached_input_tokens, 3);
        assert_eq!(usage.total_tokens, 12);
    }

    #[test]
    fn parse_responses_function_call_and_string_input() {
        let parser = OpenAiParser;
        let req = request(
            "/responses",
            json!({
                "model": "gpt-4o",
                "input": "What's the weather?",
                "tools": [{"type": "function", "name": "get_weather"}]
            }),
        );
        let res = json_response(json!({
            "status": "completed",
            "output": [
                {
                    "type": "function_call",
                    "call_id": "call_wx",
                    "name": "get_weather",
                    "arguments": "{\"city\":\"Lyon\"}"
                }
            ],
            "usage": {
                "input_tokens": 8,
                "output_tokens": 5,
                "total_tokens": 13
            }
        }));

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.messages_count, 1);
        assert_eq!(step.tool_calls.len(), 1);
        assert_eq!(step.tool_calls[0].id.as_deref(), Some("call_wx"));
        assert_eq!(step.tool_calls[0].name, "get_weather");
        assert_eq!(step.tool_calls[0].arguments, json!({"city": "Lyon"}));
        assert_eq!(step.finish_reason.as_deref(), Some("completed"));
    }

    #[test]
    fn parse_responses_streaming_text_and_completed_event() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/responses",
            json!({
                "model": "gpt-4o",
                "instructions": "Be brief.",
                "input": "Hi",
                "stream": true
            }),
        );
        let res = sse_response(vec![
            sse_event(
                "response.created",
                r#"{"type":"response.created","response":{"status":"in_progress"}}"#,
            ),
            sse_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":"Hel"}"#,
            ),
            sse_event(
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":"lo"}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"Hello"}]}],"usage":{"input_tokens":4,"output_tokens":1,"total_tokens":5,"input_tokens_details":{"cached_tokens":2}}}}"#,
            ),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert!(step.streaming);
        assert_eq!(step.system_prompt.as_deref(), Some("Be brief."));
        assert_eq!(step.messages_count, 1);
        assert_eq!(step.output_text.as_deref(), Some("Hello"));
        assert_eq!(step.finish_reason.as_deref(), Some("completed"));
        let usage = step.usage.expect("usage");
        assert_eq!(usage.input_tokens, 4);
        assert_eq!(usage.output_tokens, 1);
        assert_eq!(usage.cached_input_tokens, 2);
        assert_eq!(usage.total_tokens, 5);
    }

    #[test]
    fn parse_responses_streaming_function_call_deltas() {
        let parser = OpenAiParser;
        let req = request(
            "/v1/responses",
            json!({
                "model": "gpt-4o",
                "input": "Weather?",
                "stream": true
            }),
        );
        let res = sse_response(vec![
            sse_event(
                "response.output_item.added",
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"get_weather","arguments":""}}"#,
            ),
            sse_event(
                "response.function_call_arguments.delta",
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"city\":"}"#,
            ),
            sse_event(
                "response.function_call_arguments.delta",
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"Nice\"}"}"#,
            ),
            sse_event(
                "response.completed",
                r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"get_weather","arguments":"{\"city\":\"Nice\"}"}],"usage":{"input_tokens":6,"output_tokens":4,"total_tokens":10}}}"#,
            ),
        ]);

        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.tool_calls.len(), 1);
        assert_eq!(step.tool_calls[0].id.as_deref(), Some("call_1"));
        assert_eq!(step.tool_calls[0].arguments, json!({"city": "Nice"}));
        assert_eq!(step.finish_reason.as_deref(), Some("completed"));
    }

    #[test]
    fn parse_text_json_bodies_and_query_paths() {
        let parser = OpenAiParser;
        let req = RecordedRequest {
            method: "POST".into(),
            url: "https://proxy.example.test/v1/chat/completions?trace=1".into(),
            path: "/v1/chat/completions?trace=1".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Text(
                r#"{"model":"gpt-4o","messages":[{"role":"user","content":"Hi"}]}"#.into(),
            ),
        };
        let res = RecordedResponse {
            status: 200,
            headers: BTreeMap::new(),
            body: BodyPayload::Text(
                r#"{"choices":[{"message":{"content":"Hey"},"finish_reason":"stop"}]}"#.into(),
            ),
            sse_events: None,
        };

        assert!(parser.matches(&req));
        let step = llm_step(parser.parse(&req, &res));
        assert_eq!(step.output_text.as_deref(), Some("Hey"));
        assert_eq!(step.messages_count, 1);
    }

    #[test]
    fn parse_returns_none_without_json_request_body() {
        let parser = OpenAiParser;
        let req = RecordedRequest {
            method: "POST".into(),
            url: "https://api.openai.com/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
        };
        assert!(parser.parse(&req, &json_response(json!({}))).is_none());
    }
}

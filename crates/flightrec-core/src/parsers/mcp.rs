//! MCP JSON-RPC 2.0 protocol parser.

use serde_json::Value;

use crate::cassette::{
    BodyPayload, McpStep, Provider, RecordedRequest, RecordedResponse, SemanticStep,
};
use crate::parsers::ProtocolParser;

/// Maximum length of [`McpStep::result_preview`].
const RESULT_PREVIEW_LIMIT: usize = 240;

/// Known MCP JSON-RPC methods that identify a request even when the path does
/// not contain `/mcp`.
const MCP_METHODS: &[&str] = &[
    "initialize",
    "ping",
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/read",
    "resources/templates/list",
    "resources/subscribe",
    "resources/unsubscribe",
    "prompts/list",
    "prompts/get",
    "logging/setLevel",
    "completion/complete",
];

/// Parser for Model Context Protocol JSON-RPC 2.0 HTTP requests.
#[derive(Debug, Clone, Copy, Default)]
pub struct McpParser;

impl McpParser {
    /// Create a new MCP parser.
    pub fn new() -> Self {
        Self
    }
}

impl ProtocolParser for McpParser {
    fn provider(&self) -> Provider {
        Provider::Mcp
    }

    fn matches(&self, req: &RecordedRequest) -> bool {
        let Some(body) = json_from_payload(&req.body) else {
            return false;
        };
        if !is_jsonrpc_request(&body) {
            return false;
        }
        let Some(method) = body.get("method").and_then(Value::as_str) else {
            return false;
        };
        is_mcp_method(method) || path_looks_like_mcp(&req.path)
    }

    fn parse(&self, req: &RecordedRequest, res: &RecordedResponse) -> Option<SemanticStep> {
        let body = json_from_payload(&req.body)?;
        if !is_jsonrpc_request(&body) {
            return None;
        }
        let method = body.get("method").and_then(Value::as_str)?.to_string();
        let jsonrpc_id = body.get("id").cloned();
        let (tool_name, arguments) = extract_call_fields(&method, body.get("params"));

        let response = jsonrpc_response(res, jsonrpc_id.as_ref());
        let is_error = response.as_ref().is_some_and(response_is_error);
        let result_preview = response
            .as_ref()
            .and_then(|value| build_result_preview(&method, value));

        Some(SemanticStep::McpCall(McpStep {
            method,
            jsonrpc_id,
            tool_name,
            arguments,
            is_error,
            result_preview,
        }))
    }
}

fn is_jsonrpc_request(body: &Value) -> bool {
    body.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && body.get("method").and_then(Value::as_str).is_some()
}

fn is_mcp_method(method: &str) -> bool {
    MCP_METHODS.contains(&method)
        || method.starts_with("notifications/")
        || method.starts_with("tools/")
        || method.starts_with("resources/")
        || method.starts_with("prompts/")
}

fn path_looks_like_mcp(path: &str) -> bool {
    path.contains("/mcp")
}

fn json_from_payload(body: &BodyPayload) -> Option<Value> {
    match body {
        BodyPayload::Json(value) => Some(value.clone()),
        BodyPayload::Text(text) => serde_json::from_str(text).ok(),
        BodyPayload::Empty | BodyPayload::Base64(_) => None,
    }
}

fn extract_call_fields(method: &str, params: Option<&Value>) -> (Option<String>, Option<Value>) {
    let Some(params) = params else {
        return (None, None);
    };

    match method {
        "tools/call" | "prompts/get" => {
            let tool_name = params
                .get("name")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let arguments = params.get("arguments").cloned();
            (tool_name, arguments)
        }
        "resources/read" => {
            let uri = params
                .get("uri")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            (uri, None)
        }
        _ => (None, None),
    }
}

fn jsonrpc_response(res: &RecordedResponse, request_id: Option<&Value>) -> Option<Value> {
    if let Some(body) = json_from_payload(&res.body) {
        if is_jsonrpc_response(&body) && ids_match(request_id, body.get("id")) {
            return Some(body);
        }
    }

    let events = res.sse_events.as_ref()?;
    let mut fallback = None;
    for event in events {
        let Ok(value) = serde_json::from_str::<Value>(&event.data) else {
            continue;
        };
        if !is_jsonrpc_response(&value) {
            continue;
        }
        if ids_match(request_id, value.get("id")) {
            return Some(value);
        }
        if fallback.is_none() {
            fallback = Some(value);
        }
    }
    fallback
}

fn is_jsonrpc_response(value: &Value) -> bool {
    value.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
        && (value.get("result").is_some() || value.get("error").is_some())
}

fn ids_match(request_id: Option<&Value>, response_id: Option<&Value>) -> bool {
    match (request_id, response_id) {
        (Some(expected), Some(actual)) => expected == actual,
        (None, _) | (_, None) => true,
    }
}

fn response_is_error(response: &Value) -> bool {
    if response.get("error").is_some() {
        return true;
    }
    response
        .get("result")
        .and_then(|result| result.get("isError"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn build_result_preview(method: &str, response: &Value) -> Option<String> {
    if let Some(error) = response.get("error") {
        if let Some(message) = error.get("message").and_then(Value::as_str) {
            return Some(truncate_preview(message));
        }
        return compact_json(error);
    }

    let result = response.get("result")?;

    if let Some(text) = result
        .get("content")
        .and_then(Value::as_array)
        .and_then(|items| items.first())
        .and_then(|item| item.get("text"))
        .and_then(Value::as_str)
    {
        return Some(truncate_preview(text));
    }

    if method == "tools/list" {
        if let Some(tools) = result.get("tools").and_then(Value::as_array) {
            let count = tools.len();
            let noun = if count == 1 { "tool" } else { "tools" };
            return Some(truncate_preview(&format!("{count} {noun}")));
        }
    }

    if let Some(text) = result.as_str() {
        return Some(truncate_preview(text));
    }

    compact_json(result)
}

fn compact_json(value: &Value) -> Option<String> {
    serde_json::to_string(value)
        .ok()
        .map(|text| truncate_preview(&text))
}

fn truncate_preview(text: &str) -> String {
    let mut chars = text.chars();
    let preview: String = chars.by_ref().take(RESULT_PREVIEW_LIMIT).collect();
    if chars.next().is_some() {
        preview
    } else {
        text.to_string()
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
            url: format!("https://example.test{path}"),
            path: path.into(),
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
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

    fn parse_step(req: &RecordedRequest, res: &RecordedResponse) -> McpStep {
        let parser = McpParser::new();
        assert!(parser.matches(req));
        match parser.parse(req, res) {
            Some(SemanticStep::McpCall(step)) => step,
            other => panic!("expected MCP step, got {other:?}"),
        }
    }

    fn assert_derives_default<T: Default>() {}

    #[test]
    fn parser_reports_mcp_provider_and_default() {
        assert_derives_default::<McpParser>();
        assert_eq!(McpParser.provider(), Provider::Mcp);
        assert_eq!(McpParser::new().provider(), Provider::Mcp);
    }

    #[test]
    fn matches_jsonrpc_mcp_methods_and_mcp_paths() {
        let parser = McpParser::new();

        let initialize = request(
            "/rpc",
            json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        );
        assert!(parser.matches(&initialize));

        let tools_list = request(
            "/",
            json!({"jsonrpc": "2.0", "id": "abc", "method": "tools/list"}),
        );
        assert!(parser.matches(&tools_list));

        let notification = request(
            "/messages",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        assert!(parser.matches(&notification));

        let custom_on_mcp_path = request(
            "/mcp/v1",
            json!({"jsonrpc": "2.0", "id": 9, "method": "custom/echo"}),
        );
        assert!(parser.matches(&custom_on_mcp_path));

        let unrelated = request(
            "/rpc",
            json!({"jsonrpc": "2.0", "id": 1, "method": "eth_call"}),
        );
        assert!(!parser.matches(&unrelated));

        let missing_method = request("/mcp", json!({"jsonrpc": "2.0", "id": 1}));
        assert!(!parser.matches(&missing_method));

        let not_jsonrpc = request("/mcp", json!({"method": "tools/list"}));
        assert!(!parser.matches(&not_jsonrpc));
    }

    #[test]
    fn matches_text_json_bodies() {
        let parser = McpParser::new();
        let req = RecordedRequest {
            method: "POST".into(),
            url: "https://mcp.example.test/mcp".into(),
            path: "/mcp".into(),
            headers: BTreeMap::new(),
            body: BodyPayload::Text(r#"{"jsonrpc":"2.0","id":1,"method":"prompts/list"}"#.into()),
        };
        assert!(parser.matches(&req));
    }

    #[test]
    fn parse_initialize() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "flightrec", "version": "0.1.0"}
                }
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "demo", "version": "1.0.0"}
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "initialize");
        assert_eq!(step.jsonrpc_id, Some(json!(1)));
        assert_eq!(step.tool_name, None);
        assert_eq!(step.arguments, None);
        assert!(!step.is_error);
        let preview = step.result_preview.expect("preview");
        assert!(preview.contains("protocolVersion"));
        assert!(preview.contains("demo"));
    }

    #[test]
    fn parse_tools_list_uses_tool_count_preview() {
        let req = request(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "tools": [
                    {"name": "lookup", "description": "Find a record"},
                    {"name": "store", "description": "Save a record"}
                ]
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "tools/list");
        assert_eq!(step.jsonrpc_id, Some(json!(2)));
        assert!(!step.is_error);
        assert_eq!(step.result_preview.as_deref(), Some("2 tools"));
    }

    #[test]
    fn parse_tools_call_success() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "lookup",
                    "arguments": {"q": "hello"}
                }
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 3,
            "result": {
                "content": [{"type": "text", "text": "found 1 record"}],
                "isError": false
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "tools/call");
        assert_eq!(step.jsonrpc_id, Some(json!(3)));
        assert_eq!(step.tool_name.as_deref(), Some("lookup"));
        assert_eq!(step.arguments, Some(json!({"q": "hello"})));
        assert!(!step.is_error);
        assert_eq!(step.result_preview.as_deref(), Some("found 1 record"));
    }

    #[test]
    fn parse_tools_call_result_is_error() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {"name": "lookup", "arguments": {"q": "missing"}}
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 4,
            "result": {
                "content": [{"type": "text", "text": "record not found"}],
                "isError": true
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.tool_name.as_deref(), Some("lookup"));
        assert!(step.is_error);
        assert_eq!(step.result_preview.as_deref(), Some("record not found"));
    }

    #[test]
    fn parse_tools_call_jsonrpc_error() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {"name": "lookup", "arguments": {}}
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 5,
            "error": {"code": -32601, "message": "Method not found"}
        }));

        let step = parse_step(&req, &res);
        assert!(step.is_error);
        assert_eq!(step.result_preview.as_deref(), Some("Method not found"));
    }

    #[test]
    fn parse_resources_read_extracts_uri() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "resources/read",
                "params": {"uri": "file:///tmp/notes.txt"}
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 6,
            "result": {
                "contents": [{
                    "uri": "file:///tmp/notes.txt",
                    "mimeType": "text/plain",
                    "text": "hello resource"
                }]
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "resources/read");
        assert_eq!(step.tool_name.as_deref(), Some("file:///tmp/notes.txt"));
        assert_eq!(step.arguments, None);
        assert!(!step.is_error);
        let preview = step.result_preview.expect("preview");
        assert!(preview.contains("hello resource"));
    }

    #[test]
    fn parse_prompts_get_extracts_name_and_arguments() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "prompts/get",
                "params": {
                    "name": "summarize",
                    "arguments": {"topic": "cassette"}
                }
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": {
                "messages": [{
                    "role": "user",
                    "content": {"type": "text", "text": "Summarize the cassette"}
                }]
            }
        }));

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "prompts/get");
        assert_eq!(step.tool_name.as_deref(), Some("summarize"));
        assert_eq!(step.arguments, Some(json!({"topic": "cassette"})));
        assert!(!step.is_error);
        assert!(step
            .result_preview
            .as_deref()
            .is_some_and(|preview| preview.contains("Summarize the cassette")));
    }

    #[test]
    fn parse_streamable_http_sse_response() {
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": {"name": "lookup", "arguments": {"q": "sse"}}
            }),
        );
        let res = sse_response(vec![
            SseChunk {
                offset_ms: 4,
                event: Some("message".into()),
                data: json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {"progress": 1, "total": 2}
                })
                .to_string(),
                id: Some("evt-1".into()),
            },
            SseChunk {
                offset_ms: 9,
                event: Some("message".into()),
                data: json!({
                    "jsonrpc": "2.0",
                    "id": 8,
                    "result": {
                        "content": [{"type": "text", "text": "streamed lookup result"}],
                        "isError": false
                    }
                })
                .to_string(),
                id: Some("evt-2".into()),
            },
        ]);

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "tools/call");
        assert_eq!(step.jsonrpc_id, Some(json!(8)));
        assert_eq!(step.tool_name.as_deref(), Some("lookup"));
        assert_eq!(step.arguments, Some(json!({"q": "sse"})));
        assert!(!step.is_error);
        assert_eq!(
            step.result_preview.as_deref(),
            Some("streamed lookup result")
        );
    }

    #[test]
    fn parse_sse_jsonrpc_error() {
        let req = request(
            "/mcp",
            json!({"jsonrpc": "2.0", "id": "call-9", "method": "tools/list"}),
        );
        let res = sse_response(vec![SseChunk {
            offset_ms: 2,
            event: Some("message".into()),
            data: json!({
                "jsonrpc": "2.0",
                "id": "call-9",
                "error": {"code": -32000, "message": "server unavailable"}
            })
            .to_string(),
            id: None,
        }]);

        let step = parse_step(&req, &res);
        assert_eq!(step.jsonrpc_id, Some(json!("call-9")));
        assert!(step.is_error);
        assert_eq!(step.result_preview.as_deref(), Some("server unavailable"));
    }

    #[test]
    fn result_preview_is_bounded() {
        let long_text = "a".repeat(300);
        let req = request(
            "/mcp",
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {"name": "echo", "arguments": {"text": long_text}}
            }),
        );
        let res = json_response(json!({
            "jsonrpc": "2.0",
            "id": 10,
            "result": {
                "content": [{"type": "text", "text": long_text}]
            }
        }));

        let step = parse_step(&req, &res);
        let preview = step.result_preview.expect("preview");
        assert_eq!(preview.chars().count(), RESULT_PREVIEW_LIMIT);
        assert_eq!(preview, "a".repeat(RESULT_PREVIEW_LIMIT));
    }

    #[test]
    fn notification_without_id_parses() {
        let req = request(
            "/mcp",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        );
        let res = RecordedResponse {
            status: 202,
            headers: BTreeMap::new(),
            body: BodyPayload::Empty,
            sse_events: None,
        };

        let step = parse_step(&req, &res);
        assert_eq!(step.method, "notifications/initialized");
        assert_eq!(step.jsonrpc_id, None);
        assert!(!step.is_error);
        assert_eq!(step.result_preview, None);
    }
}

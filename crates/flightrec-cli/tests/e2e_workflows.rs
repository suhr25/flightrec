//! End-to-end CLI workflows covering record, inspect, replay, fork, and diff.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use flightrec_core::redact::REDACTED;
use flightrec_core::{BodyPayload, Cassette, Provider, SemanticStep};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

const OPENAI_SECRET: &str = "sk-live-secret-1234";
const ANTHROPIC_SECRET: &str = "sk-ant-secret-5678";

const BASELINE_OPENAI_MODEL: &str = "gpt-4o";
const BASELINE_STREAM_MODEL: &str = "gpt-4o";
const BASELINE_ANTHROPIC_MODEL: &str = "claude-sonnet-4";
const BASELINE_TOOL: &str = "lookup";
const BASELINE_MCP_TOOL: &str = "lookup_forecast";
const BASELINE_JSON_REPLY_TOOL_ARGS: &str = "{\"q\":\"weather\"}";
const BASELINE_STREAM_TEXT: &str = "Hello";
const BASELINE_ANTHROPIC_TEXT: &str = "hello from anthropic";
const BASELINE_MCP_TEXT: &str = "forecast ready";

const FORK_OPENAI_MODEL: &str = "gpt-4.1";
const FORK_TOOL: &str = "search";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MockProfile {
    Baseline,
    ForkV2,
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    body: String,
}

#[derive(Clone)]
struct MockState {
    profile: MockProfile,
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

struct MockUpstream {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockUpstream {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        self.captured.lock().expect("mock lock").clone()
    }

    fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

struct ProviderMocks {
    openai: MockUpstream,
    anthropic: MockUpstream,
    mcp: MockUpstream,
}

impl ProviderMocks {
    async fn spawn(profile: MockProfile) -> Self {
        Self {
            openai: spawn_mock(profile, openai_handler).await,
            anthropic: spawn_mock(profile, anthropic_handler).await,
            mcp: spawn_mock(profile, mcp_handler).await,
        }
    }

    fn shutdown(self) {
        self.openai.shutdown();
        self.anthropic.shutdown();
        self.mcp.shutdown();
    }
}

async fn spawn_mock<H, T>(profile: MockProfile, handler: H) -> MockUpstream
where
    H: axum::handler::Handler<T, MockState>,
    T: 'static,
{
    let state = MockState {
        profile,
        hits: Arc::new(AtomicUsize::new(0)),
        captured: Arc::new(Mutex::new(Vec::new())),
    };
    let hits = state.hits.clone();
    let captured = state.captured.clone();
    let app = Router::new().fallback(any(handler)).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    let (shutdown, shutdown_rx) = oneshot::channel();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("mock server");
    });
    MockUpstream {
        addr,
        hits,
        captured,
        shutdown: Some(shutdown),
    }
}

fn capture_request(state: &MockState, uri: &Uri, body: &Bytes) {
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .captured
        .lock()
        .expect("mock lock")
        .push(CapturedRequest {
            path: uri.path().to_string(),
            body: String::from_utf8_lossy(body).into_owned(),
        });
}

fn json_response(body: Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/json")],
        serde_json::to_vec(&body).expect("json"),
    )
        .into_response()
}

fn sse_response(events: &[String]) -> Response {
    let mut body = String::new();
    for event in events {
        body.push_str(event);
    }
    (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        body,
    )
        .into_response()
}

fn request_wants_stream(body: &Bytes) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("stream").and_then(Value::as_bool))
        .unwrap_or(false)
}

async fn openai_handler(
    State(state): State<MockState>,
    _method: Method,
    uri: Uri,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture_request(&state, &uri, &body);
    if request_wants_stream(&body) {
        sse_response(&openai_sse_events(state.profile))
    } else {
        json_response(openai_tool_completion(state.profile))
    }
}

async fn anthropic_handler(
    State(state): State<MockState>,
    _method: Method,
    uri: Uri,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture_request(&state, &uri, &body);
    json_response(anthropic_message(state.profile))
}

async fn mcp_handler(
    State(state): State<MockState>,
    _method: Method,
    uri: Uri,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    capture_request(&state, &uri, &body);
    json_response(mcp_tool_result(state.profile))
}

fn openai_tool_completion(profile: MockProfile) -> Value {
    let (model, tool, prompt_tokens, completion_tokens) = match profile {
        MockProfile::Baseline => (BASELINE_OPENAI_MODEL, BASELINE_TOOL, 20, 8),
        MockProfile::ForkV2 => (FORK_OPENAI_MODEL, FORK_TOOL, 48, 24),
    };
    json!({
        "id": "chatcmpl-tools",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call_tool_1",
                    "type": "function",
                    "function": {
                        "name": tool,
                        "arguments": BASELINE_JSON_REPLY_TOOL_ARGS
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens
        }
    })
}

fn openai_sse_events(profile: MockProfile) -> Vec<String> {
    match profile {
        MockProfile::Baseline => vec![
            sse_data(json!({
                "id": "chatcmpl-stream",
                "object": "chat.completion.chunk",
                "model": BASELINE_STREAM_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {"role": "assistant", "content": "Hel"},
                    "finish_reason": null
                }]
            })),
            sse_data(json!({
                "id": "chatcmpl-stream",
                "object": "chat.completion.chunk",
                "model": BASELINE_STREAM_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {"content": "lo"},
                    "finish_reason": null
                }]
            })),
            sse_data(json!({
                "id": "chatcmpl-stream",
                "object": "chat.completion.chunk",
                "model": BASELINE_STREAM_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": 8,
                    "completion_tokens": 2,
                    "total_tokens": 10
                }
            })),
            "data: [DONE]\n\n".to_string(),
        ],
        MockProfile::ForkV2 => vec![
            sse_data(json!({
                "id": "chatcmpl-stream-v2",
                "object": "chat.completion.chunk",
                "model": FORK_OPENAI_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "role": "assistant",
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_search_1",
                            "type": "function",
                            "function": {"name": FORK_TOOL, "arguments": ""}
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            sse_data(json!({
                "id": "chatcmpl-stream-v2",
                "object": "chat.completion.chunk",
                "model": FORK_OPENAI_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": {"arguments": "{\"q\":\"weather\"}"}
                        }]
                    },
                    "finish_reason": null
                }]
            })),
            sse_data(json!({
                "id": "chatcmpl-stream-v2",
                "object": "chat.completion.chunk",
                "model": FORK_OPENAI_MODEL,
                "choices": [{
                    "index": 0,
                    "delta": {},
                    "finish_reason": "tool_calls"
                }],
                "usage": {
                    "prompt_tokens": 40,
                    "completion_tokens": 20,
                    "total_tokens": 60
                }
            })),
            "data: [DONE]\n\n".to_string(),
        ],
    }
}

fn sse_data(value: Value) -> String {
    format!("data: {value}\n\n")
}

fn anthropic_message(profile: MockProfile) -> Value {
    let (model, input_tokens, output_tokens) = match profile {
        MockProfile::Baseline => (BASELINE_ANTHROPIC_MODEL, 12, 6),
        MockProfile::ForkV2 => (BASELINE_ANTHROPIC_MODEL, 12, 6),
    };
    json!({
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{"type": "text", "text": BASELINE_ANTHROPIC_TEXT}],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": input_tokens,
            "output_tokens": output_tokens
        }
    })
}

fn mcp_tool_result(_profile: MockProfile) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "result": {
            "content": [{"type": "text", "text": BASELINE_MCP_TEXT}],
            "isError": false
        }
    })
}

fn flightrec() -> Command {
    Command::new(env!("CARGO_BIN_EXE_flightrec"))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output, label: &str) {
    assert!(
        output.status.success(),
        "{label} failed, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn run_flightrec(args: &[&str]) -> Output {
    flightrec()
        .args(args)
        .env("NO_COLOR", "1")
        .env("FLIGHTREC_OPENAI_API_KEY", OPENAI_SECRET)
        .env("FLIGHTREC_ANTHROPIC_API_KEY", ANTHROPIC_SECRET)
        .output()
        .expect("run flightrec")
}

async fn run_flightrec_async(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        run_flightrec(&borrowed)
    })
    .await
    .expect("flightrec task")
}

fn baseline_child_script() -> String {
    workflow_child_script(ChildExpectations::Baseline)
}

fn fork_child_script() -> String {
    workflow_child_script(ChildExpectations::Fork)
}

#[derive(Clone, Copy)]
enum ChildExpectations {
    Baseline,
    Fork,
}

fn workflow_child_script(expectations: ChildExpectations) -> String {
    let (stream_request_model, stream_model, stream_marker, expect_replay_header) =
        match expectations {
            ChildExpectations::Baseline => (
                BASELINE_OPENAI_MODEL,
                BASELINE_STREAM_MODEL,
                BASELINE_STREAM_TEXT,
                false,
            ),
            ChildExpectations::Fork => (FORK_OPENAI_MODEL, FORK_OPENAI_MODEL, FORK_TOOL, true),
        };
    format!(
        r#"
import json, os, sys, urllib.request

def fail(message, code):
    sys.stderr.write(message + "\n")
    sys.exit(code)

openai = os.environ.get("OPENAI_BASE_URL", "")
anthropic = os.environ.get("ANTHROPIC_BASE_URL", "")
mcp = os.environ.get("MCP_SERVER_URL", "")
proxy = os.environ.get("FLIGHTREC_PROXY_URL", "")
if not openai.startswith("http://127.0.0.1:") or not openai.endswith("/openai/v1"):
    fail("OPENAI_BASE_URL was not injected: %r" % openai, 3)
if not anthropic.startswith("http://127.0.0.1:") or not anthropic.endswith("/anthropic"):
    fail("ANTHROPIC_BASE_URL was not injected: %r" % anthropic, 3)
if not mcp.startswith("http://127.0.0.1:") or not mcp.endswith("/mcp"):
    fail("MCP_SERVER_URL was not injected: %r" % mcp, 3)
if not proxy.startswith("http://127.0.0.1:"):
    fail("FLIGHTREC_PROXY_URL was not injected: %r" % proxy, 4)

def post(url, payload, headers):
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode(),
        headers=headers,
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        body = resp.read().decode()
        replayed = resp.headers.get("x-flightrec-replayed")
        return body, replayed

openai_headers = {{
    "Content-Type": "application/json",
    "Authorization": "Bearer " + os.environ["FLIGHTREC_OPENAI_API_KEY"],
}}
anthropic_headers = {{
    "Content-Type": "application/json",
    "x-api-key": os.environ["FLIGHTREC_ANTHROPIC_API_KEY"],
    "anthropic-version": "2023-06-01",
}}
mcp_headers = {{"Content-Type": "application/json"}}

json_body, json_replayed = post(
    openai.rstrip("/") + "/chat/completions",
    {{
        "model": "{baseline_model}",
        "messages": [{{"role": "user", "content": "look up the weather"}}],
        "tools": [{{
            "type": "function",
            "function": {{
                "name": "{baseline_tool}",
                "parameters": {{"type": "object", "properties": {{"q": {{"type": "string"}}}}}},
            }},
        }}],
    }},
    openai_headers,
)
json_payload = json.loads(json_body)
tool_calls = json_payload.get("choices", [{{}}])[0].get("message", {{}}).get("tool_calls") or []
if json_payload.get("model") != "{baseline_model}":
    fail("unexpected openai json model: %r" % json_payload.get("model"), 5)
if not tool_calls or tool_calls[0].get("function", {{}}).get("name") != "{baseline_tool}":
    fail("unexpected openai json tool call: %r" % tool_calls, 5)
if {expect_replay} and json_replayed != "true":
    fail("step 0 was not replayed from the cassette", 6)

stream_body, stream_replayed = post(
    openai.rstrip("/") + "/chat/completions",
    {{
        "model": "{stream_request_model}",
        "stream": True,
        "messages": [{{"role": "user", "content": "stream a greeting"}}],
    }},
    openai_headers,
)
if "[DONE]" not in stream_body:
    fail("sse stream missing [DONE]: %r" % stream_body, 7)
stream_text = ""
stream_tools = []
stream_models = []
for line in stream_body.splitlines():
    if not line.startswith("data:"):
        continue
    data = line[5:].strip()
    if not data or data == "[DONE]":
        continue
    chunk = json.loads(data)
    if chunk.get("model"):
        stream_models.append(chunk.get("model"))
    choices = chunk.get("choices") or []
    if not choices:
        continue
    delta = choices[0].get("delta") or {{}}
    if delta.get("content"):
        stream_text += delta.get("content")
    for call in delta.get("tool_calls") or []:
        name = (call.get("function") or {{}}).get("name")
        if name:
            stream_tools.append(name)
if {stream_model:?} not in stream_models:
    fail("unexpected sse model: %r" % stream_models, 7)
if {expect_replay}:
    if {stream_marker:?} not in stream_tools:
        fail("unexpected live sse tool calls: %r payload=%r" % (stream_tools, stream_body), 7)
    if stream_replayed == "true":
        fail("step 1 was replayed instead of forwarded live", 8)
elif stream_text != {stream_marker:?}:
    fail("unexpected sse text: %r payload=%r" % (stream_text, stream_body), 7)

anthropic_body, _ = post(
    anthropic.rstrip("/") + "/v1/messages",
    {{
        "model": "{anthropic_model}",
        "max_tokens": 32,
        "messages": [{{"role": "user", "content": "hello anthropic"}}],
    }},
    anthropic_headers,
)
anthropic_payload = json.loads(anthropic_body)
anthropic_text = ""
for block in anthropic_payload.get("content") or []:
    if block.get("type") == "text":
        anthropic_text += block.get("text") or ""
if anthropic_payload.get("model") != "{anthropic_model}":
    fail("unexpected anthropic model: %r" % anthropic_payload.get("model"), 9)
if anthropic_text != {anthropic_text:?}:
    fail("unexpected anthropic text: %r" % anthropic_text, 9)

mcp_body, _ = post(
    mcp,
    {{
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {{"name": "{mcp_tool}", "arguments": {{"city": "Paris"}}}},
    }},
    mcp_headers,
)
mcp_payload = json.loads(mcp_body)
mcp_text = ""
for block in (mcp_payload.get("result") or {{}}).get("content") or []:
    mcp_text += block.get("text") or ""
if mcp_text != {mcp_text:?}:
    fail("unexpected mcp result: %r" % mcp_text, 10)
sys.exit(0)
"#,
        baseline_model = BASELINE_OPENAI_MODEL,
        stream_request_model = stream_request_model,
        baseline_tool = BASELINE_TOOL,
        expect_replay = if expect_replay_header {
            "True"
        } else {
            "False"
        },
        stream_marker = stream_marker,
        stream_model = stream_model,
        anthropic_model = BASELINE_ANTHROPIC_MODEL,
        anthropic_text = BASELINE_ANTHROPIC_TEXT,
        mcp_tool = BASELINE_MCP_TOOL,
        mcp_text = BASELINE_MCP_TEXT,
    )
}

async fn record_baseline(dir: &TempDir, mocks: &ProviderMocks) -> PathBuf {
    let output_path = dir.path().join("baseline.json");
    let output = run_flightrec_async(vec![
        "record".into(),
        "--output".into(),
        output_path.to_str().unwrap().to_string(),
        "--openai-upstream".into(),
        mocks.openai.url(),
        "--anthropic-upstream".into(),
        mocks.anthropic.url(),
        "--mcp-upstream".into(),
        mocks.mcp.url(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        baseline_child_script(),
    ])
    .await;
    assert_success(&output, "record");
    output_path
}

fn header_value<'a>(
    headers: &'a std::collections::BTreeMap<String, String>,
    name: &str,
) -> Option<&'a str> {
    headers
        .iter()
        .find(|(header, _)| header.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn llm_step(cassette: &Cassette, index: usize) -> &flightrec_core::LlmStep {
    match cassette.interactions[index].semantic.as_ref() {
        Some(SemanticStep::LlmCall(step)) => step,
        other => panic!("expected llm step at {index}, got {other:?}"),
    }
}

fn assert_recorded_cassette(path: &Path) {
    assert!(path.exists(), "cassette file should be written");
    let cassette_json = std::fs::read_to_string(path).expect("read cassette");
    let _: Value = serde_json::from_str(&cassette_json).expect("valid cassette JSON");
    assert!(
        !cassette_json.contains(OPENAI_SECRET),
        "cassette must not contain the raw OpenAI API key"
    );
    assert!(
        !cassette_json.contains(ANTHROPIC_SECRET),
        "cassette must not contain the raw Anthropic API key"
    );

    let cassette = Cassette::load_from_path(path).expect("load cassette");
    assert_eq!(cassette.metadata.name, "baseline");
    assert_eq!(cassette.interactions.len(), 4);
    assert_eq!(cassette.metadata.summary.total_interactions, 4);
    assert_eq!(cassette.metadata.summary.llm_calls, 3);
    assert_eq!(cassette.metadata.summary.mcp_calls, 1);
    assert!(
        cassette.metadata.summary.total_tokens.total_tokens > 0,
        "expected parsed token counts"
    );
    assert!(
        cassette
            .metadata
            .summary
            .estimated_cost_usd
            .is_some_and(|cost| cost > 0.0),
        "expected estimated cost, got {:?}",
        cassette.metadata.summary.estimated_cost_usd
    );

    let openai_json = &cassette.interactions[0];
    assert_eq!(openai_json.provider, Provider::OpenAi);
    assert_eq!(
        header_value(&openai_json.request.headers, "authorization"),
        Some(REDACTED)
    );
    let json_step = llm_step(&cassette, 0);
    assert_eq!(json_step.model, BASELINE_OPENAI_MODEL);
    assert!(!json_step.streaming);
    assert_eq!(json_step.tool_calls.len(), 1);
    assert_eq!(json_step.tool_calls[0].name, BASELINE_TOOL);
    let json_usage = json_step.usage.as_ref().expect("json usage");
    assert_eq!(json_usage.total_tokens, 28);
    assert!(json_step.cost_usd.is_some_and(|cost| cost > 0.0));

    let openai_sse = &cassette.interactions[1];
    assert_eq!(openai_sse.provider, Provider::OpenAi);
    let sse_events = openai_sse
        .response
        .sse_events
        .as_ref()
        .expect("sse chunks recorded");
    assert!(
        sse_events.len() >= 4,
        "expected SSE chunks to be saved, got {}",
        sse_events.len()
    );
    assert!(sse_events.iter().any(|event| event.data.contains("Hel")));
    assert!(sse_events.iter().any(|event| event.data.contains("[DONE]")));
    let sse_step = llm_step(&cassette, 1);
    assert_eq!(sse_step.model, BASELINE_STREAM_MODEL);
    assert!(sse_step.streaming);
    assert_eq!(sse_step.output_text.as_deref(), Some(BASELINE_STREAM_TEXT));
    let sse_usage = sse_step.usage.as_ref().expect("sse usage");
    assert_eq!(sse_usage.total_tokens, 10);
    assert!(sse_step.cost_usd.is_some_and(|cost| cost > 0.0));

    let anthropic = &cassette.interactions[2];
    assert_eq!(anthropic.provider, Provider::Anthropic);
    assert_eq!(
        header_value(&anthropic.request.headers, "x-api-key"),
        Some(REDACTED)
    );
    let anthropic_step = llm_step(&cassette, 2);
    assert_eq!(anthropic_step.model, BASELINE_ANTHROPIC_MODEL);
    assert_eq!(
        anthropic_step.output_text.as_deref(),
        Some(BASELINE_ANTHROPIC_TEXT)
    );
    let anthropic_usage = anthropic_step.usage.as_ref().expect("anthropic usage");
    assert_eq!(anthropic_usage.input_tokens, 12);
    assert_eq!(anthropic_usage.output_tokens, 6);
    assert!(anthropic_step.cost_usd.is_some_and(|cost| cost > 0.0));

    let mcp = &cassette.interactions[3];
    assert_eq!(mcp.provider, Provider::Mcp);
    match mcp.semantic.as_ref() {
        Some(SemanticStep::McpCall(step)) => {
            assert_eq!(step.method, "tools/call");
            assert_eq!(step.tool_name.as_deref(), Some(BASELINE_MCP_TOOL));
            assert!(!step.is_error);
        }
        other => panic!("expected mcp step, got {other:?}"),
    }
    match &mcp.request.body {
        BodyPayload::Json(value) => {
            assert_eq!(value["method"], "tools/call");
        }
        other => panic!("expected mcp json body, got {other:?}"),
    }
}

fn inspect_json(path: &Path) -> Value {
    let output = run_flightrec(&["inspect", path.to_str().unwrap(), "--format", "json"]);
    assert_success(&output, "inspect json");
    serde_json::from_str(&stdout(&output)).expect("inspect json")
}

fn inspect_markdown(path: &Path) -> String {
    let output = run_flightrec(&["inspect", path.to_str().unwrap(), "--format", "markdown"]);
    assert_success(&output, "inspect markdown");
    stdout(&output)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_multi_provider_lifecycle_record_inspect_replay() {
    let mocks = ProviderMocks::spawn(MockProfile::Baseline).await;
    let dir = TempDir::new().unwrap();
    let baseline = record_baseline(&dir, &mocks).await;

    assert_eq!(mocks.openai.hits(), 2);
    assert_eq!(mocks.anthropic.hits(), 1);
    assert_eq!(mocks.mcp.hits(), 1);
    assert_eq!(mocks.openai.captured()[0].path, "/v1/chat/completions");
    assert_eq!(mocks.anthropic.captured()[0].path, "/v1/messages");
    assert_eq!(mocks.mcp.captured()[0].path, "/");

    assert_recorded_cassette(&baseline);

    let inspection = inspect_json(&baseline);
    assert_eq!(inspection["name"], "baseline");
    assert_eq!(inspection["total_steps"], 4);
    assert_eq!(inspection["llm_calls"], 3);
    assert_eq!(inspection["mcp_calls"], 1);
    assert!(inspection["total_tokens"].as_u64().unwrap_or(0) > 0);
    assert!(inspection["total_cost_usd"].as_f64().unwrap_or(0.0) > 0.0);
    let models = inspection["models"]
        .as_array()
        .expect("models array")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(models.contains(&BASELINE_OPENAI_MODEL));
    assert!(models.contains(&BASELINE_ANTHROPIC_MODEL));
    assert_eq!(
        inspection["steps"][0]["model_or_method"],
        BASELINE_OPENAI_MODEL
    );
    assert_eq!(inspection["steps"][0]["tools"][0], BASELINE_TOOL);
    assert_eq!(
        inspection["steps"][1]["model_or_method"],
        BASELINE_STREAM_MODEL
    );
    assert_eq!(
        inspection["steps"][2]["model_or_method"],
        BASELINE_ANTHROPIC_MODEL
    );
    assert_eq!(inspection["steps"][3]["protocol"], "mcp");
    assert_eq!(inspection["steps"][3]["tools"][0], BASELINE_MCP_TOOL);
    assert!(inspection["steps"][3]["model_or_method"]
        .as_str()
        .unwrap_or("")
        .contains("tools/call"));

    let markdown = inspect_markdown(&baseline);
    assert!(markdown.contains("# Cassette: baseline"));
    assert!(markdown.contains("| Total steps | 4 |"));
    assert!(markdown.contains(BASELINE_OPENAI_MODEL));
    assert!(markdown.contains(BASELINE_ANTHROPIC_MODEL));
    assert!(markdown.contains(BASELINE_TOOL));
    assert!(markdown.contains("tools/call"));
    assert!(markdown.contains(BASELINE_MCP_TOOL));

    mocks.shutdown();

    let replay = run_flightrec_async(vec![
        "replay".into(),
        baseline.to_str().unwrap().to_string(),
        "--strict".into(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        baseline_child_script(),
    ])
    .await;
    assert_eq!(
        replay.status.code(),
        Some(0),
        "offline replay failed, status={:?}\nstdout:\n{}\nstderr:\n{}",
        replay.status.code(),
        stdout(&replay),
        stderr(&replay)
    );
    let err = stderr(&replay);
    assert!(
        err.contains("replayed 4 steps")
            && err.contains("0 unmatched misses")
            && err.contains("4 total steps"),
        "stderr should include a replay summary, got: {err}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_at_step_one_then_diff_detects_model_and_tool_regressions() {
    let baseline_mocks = ProviderMocks::spawn(MockProfile::Baseline).await;
    let dir = TempDir::new().unwrap();
    let baseline = record_baseline(&dir, &baseline_mocks).await;
    assert_recorded_cassette(&baseline);
    baseline_mocks.shutdown();

    let mock_v2 = ProviderMocks::spawn(MockProfile::ForkV2).await;
    let candidate = dir.path().join("candidate.json");
    let fork = run_flightrec_async(vec![
        "fork".into(),
        baseline.to_str().unwrap().to_string(),
        "--at".into(),
        "1".into(),
        "--output".into(),
        candidate.to_str().unwrap().to_string(),
        "--openai-upstream".into(),
        mock_v2.openai.url(),
        "--anthropic-upstream".into(),
        mock_v2.anthropic.url(),
        "--mcp-upstream".into(),
        mock_v2.mcp.url(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        fork_child_script(),
    ])
    .await;
    assert_success(&fork, "fork");
    let fork_err = stderr(&fork);
    assert!(
        fork_err.contains("replayed 1 step")
            && fork_err.contains("3 live steps")
            && fork_err.contains("saved to"),
        "stderr should include a fork summary, got: {fork_err}"
    );

    assert_eq!(
        mock_v2.openai.hits(),
        1,
        "mock_v2 must not receive replayed step 0, got {:?}",
        mock_v2.openai.captured()
    );
    let live_openai = &mock_v2.openai.captured()[0];
    assert_eq!(live_openai.path, "/v1/chat/completions");
    assert!(
        live_openai.body.contains("\"stream\": true")
            || live_openai.body.contains("\"stream\":true"),
        "live openai request should be the streaming step, got {}",
        live_openai.body
    );
    assert!(
        !live_openai.body.contains("look up the weather"),
        "mock_v2 must not receive step 0, got {}",
        live_openai.body
    );
    assert_eq!(mock_v2.anthropic.hits(), 1);
    assert_eq!(mock_v2.mcp.hits(), 1);

    assert!(candidate.exists(), "candidate cassette should be written");
    let candidate_json = std::fs::read_to_string(&candidate).expect("read candidate");
    let candidate_value: Value =
        serde_json::from_str(&candidate_json).expect("valid candidate JSON");
    assert_eq!(
        candidate_value["metadata"]["tags"]["forked_from"].as_str(),
        Some("baseline")
    );
    assert_eq!(
        candidate_value["metadata"]["tags"]["fork_step"].as_str(),
        Some("1")
    );

    let cassette = Cassette::load_from_path(&candidate).expect("load candidate");
    assert_eq!(
        cassette
            .metadata
            .tags
            .get("forked_from")
            .map(String::as_str),
        Some("baseline")
    );
    assert_eq!(
        cassette.metadata.tags.get("fork_step").map(String::as_str),
        Some("1")
    );
    assert_eq!(cassette.interactions.len(), 4);
    let replayed = llm_step(&cassette, 0);
    assert_eq!(replayed.model, BASELINE_OPENAI_MODEL);
    assert_eq!(replayed.tool_calls[0].name, BASELINE_TOOL);
    let live_stream = llm_step(&cassette, 1);
    assert_eq!(live_stream.model, FORK_OPENAI_MODEL);
    assert!(live_stream.streaming);
    assert_eq!(live_stream.tool_calls[0].name, FORK_TOOL);
    let live_usage = live_stream.usage.as_ref().expect("fork sse usage");
    assert_eq!(live_usage.total_tokens, 60);

    mock_v2.shutdown();

    let report = dir.path().join("report.md");
    let markdown_diff = run_flightrec(&[
        "diff",
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--format",
        "markdown",
        "--output",
        report.to_str().unwrap(),
    ]);
    assert_eq!(
        markdown_diff.status.code(),
        Some(0),
        "ungated diff should exit 0, status={:?}\nstdout:\n{}\nstderr:\n{}",
        markdown_diff.status.code(),
        stdout(&markdown_diff),
        stderr(&markdown_diff)
    );
    assert!(report.exists(), "report.md should be written");
    let report_text = std::fs::read_to_string(&report).expect("read report.md");
    assert!(report_text.contains("# Trajectory diff:"));
    assert!(report_text.contains("| Metric | Baseline | Candidate | Delta |"));
    assert_eq!(report_text, stdout(&markdown_diff));

    let gated = run_flightrec(&[
        "diff",
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--fail-on-tool-drift",
        "--fail-on-model-change",
        "--format",
        "json",
    ]);
    assert_eq!(
        gated.status.code(),
        Some(1),
        "gated diff should exit 1, status={:?}\nstdout:\n{}\nstderr:\n{}",
        gated.status.code(),
        stdout(&gated),
        stderr(&gated)
    );
    let gated_json: Value = serde_json::from_str(&stdout(&gated)).expect("diff json");
    assert_eq!(gated_json["passed"], false);
    assert_eq!(gated_json["tool_drift"], true);
    assert_eq!(gated_json["model_changed"], true);
    let rules = gated_json["regressions"]
        .as_array()
        .expect("regressions")
        .iter()
        .filter_map(|item| item.get("rule").and_then(Value::as_str))
        .collect::<Vec<_>>();
    assert!(
        rules.contains(&"fail_on_tool_drift"),
        "expected tool drift regression, got {rules:?}"
    );
    assert!(
        rules.contains(&"fail_on_model_change"),
        "expected model change regression, got {rules:?}"
    );
}

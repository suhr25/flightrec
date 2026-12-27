//! Integration tests for the async HTTP recording proxy.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use flightrec_core::redact::{Redactor, REDACTED};
use flightrec_core::{BodyPayload, Cassette, Provider, SemanticStep};
use flightrec_proxy::{RecordConfig, RecordProxy, UpstreamRouter};
use serde_json::{json, Value};
use tokio::sync::oneshot;

#[derive(Clone, Debug)]
struct CapturedRequest {
    method: String,
    path: String,
    query: Option<String>,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

#[derive(Clone, Default)]
struct MockState {
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
}

struct MockUpstream {
    addr: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockUpstream {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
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

async fn spawn_mock() -> MockUpstream {
    let state = MockState::default();
    let captured = state.captured.clone();
    let app = Router::new().fallback(any(mock_handler)).with_state(state);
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
        captured,
        shutdown: Some(shutdown),
    }
}

async fn mock_handler(
    State(state): State<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let mut captured_headers = BTreeMap::new();
    for (name, value) in &headers {
        if let Ok(value) = value.to_str() {
            captured_headers.insert(name.as_str().to_string(), value.to_string());
        }
    }
    state
        .captured
        .lock()
        .expect("mock lock")
        .push(CapturedRequest {
            method: method.to_string(),
            path: uri.path().to_string(),
            query: uri.query().map(ToOwned::to_owned),
            headers: captured_headers,
            body: body.to_vec(),
        });

    let path = uri.path();
    if path.ends_with("/chat/completions") {
        return json_response(json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "model": "gpt-4o",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hello from openai"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 1000,
                "completion_tokens": 500,
                "total_tokens": 1500
            }
        }));
    }
    if path.ends_with("/messages") {
        return json_response(json!({
            "id": "msg_test",
            "type": "message",
            "role": "assistant",
            "model": "claude-3-5-sonnet",
            "content": [{"type": "text", "text": "hello from anthropic"}],
            "stop_reason": "end_turn",
            "usage": {"input_tokens": 200, "output_tokens": 50}
        }));
    }
    if path == "/" || path.ends_with("/mcp") {
        return json_response(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": {"tools": [{"name": "search"}]}
        }));
    }
    json_response(json!({"ok": true, "path": path}))
}

fn json_response(body: Value) -> axum::response::Response {
    (
        [("content-type", "application/json")],
        serde_json::to_vec(&body).expect("json"),
    )
        .into_response()
}

fn proxy_url(addr: SocketAddr, path: &str) -> String {
    format!("http://{addr}{path}")
}

async fn start_proxy(
    router: UpstreamRouter,
    output_path: Option<std::path::PathBuf>,
) -> flightrec_proxy::ProxyHandle {
    let mut config = RecordConfig::new("127.0.0.1:0".parse().unwrap(), "proxy-test");
    config.router = router;
    config.redactor = Redactor::default();
    config.output_path = output_path;
    config.extra_metadata = BTreeMap::from([("suite".into(), "record-proxy".into())]);
    RecordProxy::start(config).await.expect("start proxy")
}

#[tokio::test]
async fn prefix_and_default_routing_forward_stripped_paths() {
    let openai = spawn_mock().await;
    let anthropic = spawn_mock().await;
    let mcp = spawn_mock().await;
    let fallback = spawn_mock().await;

    let mut router = UpstreamRouter::new();
    router.insert("/openai", openai.url());
    router.insert("/anthropic", anthropic.url());
    router.insert("/mcp", mcp.url());
    router.default_upstream = Some(fallback.url());

    let proxy = start_proxy(router, None).await;
    let addr = proxy.local_addr();
    assert_ne!(addr.port(), 0);

    let client = reqwest::Client::new();

    let openai_resp = client
        .post(proxy_url(addr, "/openai/v1/chat/completions?trace=1"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(openai_resp.status(), 200);

    let anthropic_resp = client
        .post(proxy_url(addr, "/anthropic/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"claude-3-5-sonnet","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(anthropic_resp.status(), 200);

    let mcp_resp = client
        .post(proxy_url(addr, "/mcp"))
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(mcp_resp.status(), 200);

    let default_resp = client
        .get(proxy_url(addr, "/health?ready=true"))
        .send()
        .await
        .unwrap();
    assert_eq!(default_resp.status(), 200);

    let cassette = proxy.shutdown().await.expect("shutdown");

    let openai_hit = &openai.captured()[0];
    assert_eq!(openai_hit.method, "POST");
    assert_eq!(openai_hit.path, "/v1/chat/completions");
    assert_eq!(openai_hit.query.as_deref(), Some("trace=1"));
    assert!(!openai_hit.body.is_empty());

    let anthropic_hit = &anthropic.captured()[0];
    assert_eq!(anthropic_hit.method, "POST");
    assert_eq!(anthropic_hit.path, "/v1/messages");
    assert!(!anthropic_hit.body.is_empty());

    let mcp_hit = &mcp.captured()[0];
    assert_eq!(mcp_hit.method, "POST");
    assert_eq!(mcp_hit.path, "/");
    assert!(!mcp_hit.body.is_empty());

    let fallback_hit = &fallback.captured()[0];
    assert_eq!(fallback_hit.method, "GET");
    assert_eq!(fallback_hit.path, "/health");
    assert_eq!(fallback_hit.query.as_deref(), Some("ready=true"));
    assert!(fallback_hit.body.is_empty());

    assert_eq!(cassette.interactions.len(), 4);
    assert_eq!(
        cassette.interactions[0].request.path,
        "/v1/chat/completions"
    );
    assert_eq!(cassette.interactions[1].request.path, "/v1/messages");
    assert_eq!(
        cassette.metadata.tags.get("suite").map(String::as_str),
        Some("record-proxy")
    );

    openai.shutdown();
    anthropic.shutdown();
    mcp.shutdown();
    fallback.shutdown();
}

#[tokio::test]
async fn redacts_secrets_in_cassette_but_forwards_original_headers() {
    let upstream = spawn_mock().await;
    let mut router = UpstreamRouter::new();
    router.insert("/openai", upstream.url());

    let proxy = start_proxy(router, None).await;
    let client = reqwest::Client::new();
    let secret = "sk-test-secret-value-1234567890";
    let api_key = "anthropic-live-key-abcdef";

    let response = client
        .post(proxy_url(proxy.local_addr(), "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {secret}"))
        .header("x-api-key", api_key)
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);

    let cassette = proxy.shutdown().await.expect("shutdown");
    let captured = &upstream.captured()[0];
    assert_eq!(
        captured.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {secret}").as_str())
    );
    assert_eq!(
        captured.headers.get("x-api-key").map(String::as_str),
        Some(api_key)
    );

    let recorded = &cassette.interactions[0].request.headers;
    let recorded_auth = recorded
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str());
    let recorded_key = recorded
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("x-api-key"))
        .map(|(_, value)| value.as_str());
    assert_eq!(recorded_auth, Some(REDACTED));
    assert_eq!(recorded_key, Some(REDACTED));
    assert!(!cassette.to_json_pretty().unwrap().contains(secret));
    assert!(!cassette.to_json_pretty().unwrap().contains(api_key));

    upstream.shutdown();
}

#[tokio::test]
async fn records_semantic_steps_cost_summary_and_cassette_file() {
    let openai = spawn_mock().await;
    let anthropic = spawn_mock().await;
    let mcp = spawn_mock().await;

    let mut router = UpstreamRouter::new();
    router.insert("/openai", openai.url());
    router.insert("/anthropic", anthropic.url());
    router.insert("/mcp", mcp.url());

    let dir = tempfile::tempdir().expect("tempdir");
    let output_path = dir.path().join("session.cassette.json");
    let proxy = start_proxy(router, Some(output_path.clone())).await;
    let client = reqwest::Client::new();
    let addr = proxy.local_addr();

    client
        .post(proxy_url(addr, "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    client
        .post(proxy_url(addr, "/anthropic/v1/messages"))
        .header("content-type", "application/json")
        .header("anthropic-version", "2023-06-01")
        .body(r#"{"model":"claude-3-5-sonnet","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    client
        .post(proxy_url(addr, "/mcp"))
        .header("content-type", "application/json")
        .body(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
        .send()
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(5)).await;
    let cassette = proxy.shutdown().await.expect("shutdown");

    assert_eq!(cassette.interactions.len(), 3);
    assert_eq!(cassette.interactions[0].provider, Provider::OpenAi);
    match &cassette.interactions[0].semantic {
        Some(SemanticStep::LlmCall(step)) => {
            assert_eq!(step.model, "gpt-4o");
            assert_eq!(step.output_text.as_deref(), Some("hello from openai"));
            let usage = step.usage.expect("openai usage");
            assert_eq!(usage.input_tokens, 1000);
            assert_eq!(usage.output_tokens, 500);
            let cost = step.cost_usd.expect("openai cost");
            assert!(
                (cost - 0.0075).abs() < 1e-12,
                "unexpected openai cost {cost}"
            );
        }
        other => panic!("expected openai llm step, got {other:?}"),
    }

    assert_eq!(cassette.interactions[1].provider, Provider::Anthropic);
    match &cassette.interactions[1].semantic {
        Some(SemanticStep::LlmCall(step)) => {
            assert_eq!(step.model, "claude-3-5-sonnet");
            let usage = step.usage.expect("anthropic usage");
            assert_eq!(usage.input_tokens, 200);
            assert_eq!(usage.output_tokens, 50);
            assert!(step.cost_usd.is_some());
        }
        other => panic!("expected anthropic llm step, got {other:?}"),
    }

    assert_eq!(cassette.interactions[2].provider, Provider::Mcp);
    match &cassette.interactions[2].semantic {
        Some(SemanticStep::McpCall(step)) => {
            assert_eq!(step.method, "tools/list");
            assert!(!step.is_error);
        }
        other => panic!("expected mcp step, got {other:?}"),
    }

    assert_eq!(cassette.metadata.summary.total_interactions, 3);
    assert_eq!(cassette.metadata.summary.llm_calls, 2);
    assert_eq!(cassette.metadata.summary.mcp_calls, 1);
    assert_eq!(cassette.metadata.summary.total_tokens.input_tokens, 1200);
    assert_eq!(cassette.metadata.summary.total_tokens.output_tokens, 550);
    let summary_cost = cassette
        .metadata
        .summary
        .estimated_cost_usd
        .expect("summary cost");
    assert!(summary_cost > 0.0075);

    assert!(output_path.exists());
    let reloaded = Cassette::load_from_path(&output_path).expect("reload cassette");
    assert_eq!(reloaded.interactions.len(), 3);
    assert_eq!(reloaded.metadata.summary.llm_calls, 2);
    assert_eq!(reloaded.metadata.name, "proxy-test");
    match &reloaded.interactions[0].request.body {
        BodyPayload::Json(value) => assert_eq!(value["model"], "gpt-4o"),
        other => panic!("expected json body, got {other:?}"),
    }

    openai.shutdown();
    anthropic.shutdown();
    mcp.shutdown();
}

#[tokio::test]
async fn header_override_routes_to_alternate_upstream() {
    let primary = spawn_mock().await;
    let override_upstream = spawn_mock().await;
    let mut router = UpstreamRouter::new();
    router.insert("/openai", primary.url());

    let proxy = start_proxy(router, None).await;
    let client = reqwest::Client::new();
    let response = client
        .post(proxy_url(proxy.local_addr(), "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .header("x-flightrec-upstream", override_upstream.url())
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let _ = proxy.shutdown().await.unwrap();

    assert!(primary.captured().is_empty());
    assert_eq!(override_upstream.captured()[0].path, "/v1/chat/completions");
    assert!(!override_upstream.captured()[0]
        .headers
        .keys()
        .any(|name| name.eq_ignore_ascii_case("x-flightrec-upstream")));

    primary.shutdown();
    override_upstream.shutdown();
}

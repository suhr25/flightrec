//! Integration tests for offline replay and hybrid step-N fork proxies.

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{header, HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, post};
use axum::Router;
use chrono::Utc;
use flightrec_core::redact::Redactor;
use flightrec_core::{
    BodyPayload, Cassette, Interaction, MatchMode, Provider, RecordedRequest, RecordedResponse,
    SemanticStep, SseChunk,
};
use flightrec_proxy::{
    ForkConfig, ForkProxy, RecordConfig, RecordProxy, ReplayConfig, ReplayProxy, ReplayTimingMode,
    UpstreamRouter,
};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

fn json_headers() -> BTreeMap<String, String> {
    BTreeMap::from([("content-type".into(), "application/json".into())])
}

fn sse_headers() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("content-type".into(), "text/event-stream".into()),
        ("transfer-encoding".into(), "chunked".into()),
        ("content-length".into(), "999".into()),
        ("cache-control".into(), "no-cache".into()),
    ])
}

fn json_interaction(index: usize, path: &str, user: &str, reply: &str) -> Interaction {
    Interaction {
        index,
        id: Uuid::new_v4().to_string(),
        timestamp: Utc::now(),
        offset_ms: index as u64,
        duration_ms: 5,
        provider: Provider::OpenAi,
        request: RecordedRequest {
            method: "POST".into(),
            url: format!("https://api.openai.com{path}"),
            path: path.into(),
            headers: json_headers(),
            body: BodyPayload::Json(json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": user}]
            })),
        },
        response: RecordedResponse {
            status: 200,
            headers: json_headers(),
            body: BodyPayload::Json(json!({
                "id": format!("chatcmpl-{index}"),
                "object": "chat.completion",
                "model": "gpt-4o",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": reply},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
            })),
            sse_events: None,
        },
        semantic: None,
    }
}

fn sse_interaction(index: usize) -> Interaction {
    Interaction {
        index,
        id: Uuid::new_v4().to_string(),
        timestamp: Utc::now(),
        offset_ms: index as u64,
        duration_ms: 8,
        provider: Provider::OpenAi,
        request: RecordedRequest {
            method: "POST".into(),
            url: "https://api.openai.com/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: json_headers(),
            body: BodyPayload::Json(json!({
                "model": "gpt-4o",
                "stream": true,
                "messages": [{"role": "user", "content": "stream please"}]
            })),
        },
        response: RecordedResponse {
            status: 200,
            headers: sse_headers(),
            body: BodyPayload::Text("data: Hel\n\ndata: lo\n\ndata: [DONE]\n\n".into()),
            sse_events: Some(vec![
                SseChunk {
                    offset_ms: 0,
                    event: None,
                    data: r#"{"choices":[{"delta":{"content":"Hel"}}]}"#.into(),
                    id: None,
                },
                SseChunk {
                    offset_ms: 1,
                    event: None,
                    data: r#"{"choices":[{"delta":{"content":"lo"}}]}"#.into(),
                    id: None,
                },
                SseChunk {
                    offset_ms: 2,
                    event: None,
                    data: "[DONE]".into(),
                    id: None,
                },
            ]),
        },
        semantic: None,
    }
}

fn mixed_cassette() -> Cassette {
    let mut cassette = Cassette::new("replay-source", vec!["flightrec".into(), "record".into()]);
    cassette.push_interaction(json_interaction(
        0,
        "/v1/chat/completions",
        "hello json",
        "hello from cassette",
    ));
    cassette.push_interaction(sse_interaction(1));
    cassette
}

fn proxy_url(addr: SocketAddr, path: &str) -> String {
    format!("http://{addr}{path}")
}

async fn start_replay(cassette: Cassette, mode: MatchMode) -> flightrec_proxy::ReplayHandle {
    let mut config = ReplayConfig::new("127.0.0.1:0".parse().unwrap(), cassette);
    config.match_mode = mode;
    config.timing = ReplayTimingMode::Instant;
    config.fail_on_unmatched = true;
    ReplayProxy::start(config)
        .await
        .expect("start replay proxy")
}

async fn replay_json_and_sse(mode: MatchMode) {
    let cassette = mixed_cassette();
    let proxy = start_replay(cassette, mode).await;
    assert_ne!(proxy.local_addr().port(), 0);
    let client = reqwest::Client::new();
    let addr = proxy.local_addr();

    let json_body = match mode {
        MatchMode::Fuzzy => {
            r#"{"model":"gpt-4o","temperature":0.9,"messages":[{"role":"user","content":"hello json"}]}"#
        }
        MatchMode::Strict | MatchMode::Sequential => {
            r#"{"model":"gpt-4o","messages":[{"role":"user","content":"hello json"}]}"#
        }
    };

    let json_resp = client
        .post(proxy_url(addr, "/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(json_body)
        .send()
        .await
        .expect("json replay");
    assert_eq!(json_resp.status(), 200);
    assert_eq!(
        json_resp
            .headers()
            .get("x-flightrec-replayed")
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        json_resp
            .headers()
            .get("x-flightrec-step-index")
            .and_then(|value| value.to_str().ok()),
        Some("0")
    );
    assert!(json_resp.headers().get("content-length").is_some());
    let json_payload: Value = json_resp.json().await.expect("json body");
    assert_eq!(
        json_payload["choices"][0]["message"]["content"],
        "hello from cassette"
    );

    let sse_body = match mode {
        MatchMode::Fuzzy => {
            r#"{"model":"gpt-4o","stream":true,"temperature":0.2,"messages":[{"role":"user","content":"stream please"}]}"#
        }
        MatchMode::Strict | MatchMode::Sequential => {
            r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"stream please"}]}"#
        }
    };
    let sse_resp = client
        .post(proxy_url(addr, "/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(sse_body)
        .send()
        .await
        .expect("sse replay");
    assert_eq!(sse_resp.status(), 200);
    assert_eq!(
        sse_resp
            .headers()
            .get("x-flightrec-replayed")
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    assert_eq!(
        sse_resp
            .headers()
            .get("x-flightrec-step-index")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    let content_type = sse_resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "unexpected SSE content type {content_type}"
    );
    let sse_text = sse_resp.text().await.expect("sse body");
    assert!(
        sse_text.contains("Hel"),
        "missing first SSE delta: {sse_text}"
    );
    assert!(
        sse_text.contains("lo"),
        "missing second SSE delta: {sse_text}"
    );
    assert!(
        sse_text.contains("[DONE]"),
        "missing SSE done event: {sse_text}"
    );

    let report = proxy.shutdown().await.expect("shutdown replay");
    assert_eq!(report.matched_count, 2);
    assert_eq!(report.unmatched_count, 0);
    assert_eq!(report.replayed_indices, vec![0, 1]);
    assert_eq!(report.total_recorded, 2);
    assert!(report.unmatched_requests.is_empty());
}

#[tokio::test]
async fn offline_replay_strict_json_and_sse() {
    replay_json_and_sse(MatchMode::Strict).await;
}

#[tokio::test]
async fn offline_replay_fuzzy_json_and_sse() {
    replay_json_and_sse(MatchMode::Fuzzy).await;
}

#[tokio::test]
async fn offline_replay_sequential_json_and_sse() {
    replay_json_and_sse(MatchMode::Sequential).await;
}

#[tokio::test]
async fn unmatched_request_returns_structured_replay_miss() {
    let proxy = start_replay(mixed_cassette(), MatchMode::Strict).await;
    let client = reqwest::Client::new();
    let response = client
        .post(proxy_url(proxy.local_addr(), "/v1/embeddings"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","input":"nope"}"#)
        .send()
        .await
        .expect("unmatched request");
    assert_eq!(response.status(), 418);
    let payload: Value = response.json().await.expect("miss json");
    assert_eq!(payload["error"], "flightrec_replay_miss");
    assert_eq!(payload["method"], "POST");
    assert_eq!(payload["path"], "/v1/embeddings");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "expected miss message, got {payload}"
    );

    let report = proxy.shutdown().await.expect("shutdown replay");
    assert_eq!(report.matched_count, 0);
    assert_eq!(report.unmatched_count, 1);
    assert_eq!(report.total_recorded, 2);
    assert!(report.replayed_indices.is_empty());
    assert_eq!(report.unmatched_requests.len(), 1);
    assert_eq!(report.unmatched_requests[0].method, "POST");
    assert_eq!(report.unmatched_requests[0].path, "/v1/embeddings");
}

#[derive(Clone, Default)]
struct MockState {
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<String>>>,
}

struct MockUpstream {
    addr: SocketAddr,
    hits: Arc<AtomicUsize>,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockUpstream {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }

    fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn spawn_mock() -> MockUpstream {
    let state = MockState::default();
    let hits = state.hits.clone();
    let app = Router::new()
        .route("/v1/chat/completions", post(live_chat_handler))
        .fallback(any(mock_fallback))
        .with_state(state);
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
        shutdown: Some(shutdown),
    }
}

async fn live_chat_handler(
    State(state): State<MockState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .captured
        .lock()
        .expect("mock lock")
        .push(format!("{method} {}", uri.path()));

    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let stream = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let accept_sse = headers
        .get(header::ACCEPT)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.contains("text/event-stream"));
    if stream || accept_sse {
        return live_sse_response();
    }

    json_response(json!({
        "id": "chatcmpl-live",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hello from live upstream"},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "total_tokens": 14
        }
    }))
}

async fn mock_fallback(State(state): State<MockState>, method: Method, uri: Uri) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    json_response(json!({"ok": true, "method": method.as_str(), "path": uri.path()}))
}

fn live_sse_response() -> Response {
    let events = [
        "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Live\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-live\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":6,\"completion_tokens\":1,\"total_tokens\":7}}\n\n",
        "data: [DONE]\n\n",
    ];
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
    tokio::spawn(async move {
        for event in events {
            if tx.send(Ok(Bytes::from(event))).await.is_err() {
                break;
            }
        }
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .body(Body::from_stream(stream))
        .expect("sse response")
}

fn json_response(body: Value) -> Response {
    (
        [("content-type", "application/json")],
        serde_json::to_vec(&body).expect("json"),
    )
        .into_response()
}

async fn record_source_cassette(upstream: &str) -> Cassette {
    let mut router = UpstreamRouter::new();
    router.insert("/openai", upstream.to_string());
    let mut config = RecordConfig::new("127.0.0.1:0".parse().unwrap(), "fork-source");
    config.router = router;
    config.redactor = Redactor::default();
    let proxy = RecordProxy::start(config)
        .await
        .expect("start record proxy");
    let client = reqwest::Client::new();
    let addr = proxy.local_addr();

    for content in ["first", "second", "third"] {
        let response = client
            .post(proxy_url(addr, "/openai/v1/chat/completions"))
            .header("content-type", "application/json")
            .body(format!(
                r#"{{"model":"gpt-4o","messages":[{{"role":"user","content":"{content}"}}]}}"#
            ))
            .send()
            .await
            .expect("record request");
        assert_eq!(response.status(), 200);
    }

    proxy.shutdown().await.expect("shutdown record proxy")
}

#[tokio::test]
async fn hybrid_fork_replays_prefix_then_records_live_json_and_sse() {
    let upstream = spawn_mock().await;
    let source = record_source_cassette(&upstream.url()).await;
    assert_eq!(source.interactions.len(), 3);
    assert_eq!(upstream.hits(), 3);

    let dir = tempfile::tempdir().expect("tempdir");
    let output_path = dir.path().join("forked.cassette.json");

    let mut router = UpstreamRouter::new();
    router.insert("/openai", upstream.url());
    let mut config = ForkConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        source.clone(),
        1,
        "fork-session",
    );
    config.match_mode = MatchMode::Strict;
    config.timing = ReplayTimingMode::Instant;
    config.router = router;
    config.redactor = Redactor::default();
    config.output_path = Some(output_path.clone());

    let fork = ForkProxy::start(config).await.expect("start fork proxy");
    assert_ne!(fork.local_addr().port(), 0);
    let client = reqwest::Client::new();
    let addr = fork.local_addr();

    let replayed = client
        .post(proxy_url(addr, "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"first"}]}"#)
        .send()
        .await
        .expect("fork replay");
    assert_eq!(replayed.status(), 200);
    assert_eq!(
        replayed
            .headers()
            .get("x-flightrec-replayed")
            .and_then(|value| value.to_str().ok()),
        Some("true")
    );
    let replayed_json: Value = replayed.json().await.expect("replayed json");
    assert_eq!(
        replayed_json["choices"][0]["message"]["content"],
        "hello from live upstream"
    );
    assert_eq!(
        upstream.hits(),
        3,
        "mock upstream must not be called for the replayed prefix"
    );

    let live_json = client
        .post(proxy_url(addr, "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","messages":[{"role":"user","content":"live-json"}]}"#)
        .send()
        .await
        .expect("fork live json");
    assert_eq!(live_json.status(), 200);
    assert!(live_json.headers().get("x-flightrec-replayed").is_none());
    let live_payload: Value = live_json.json().await.expect("live json");
    assert_eq!(
        live_payload["choices"][0]["message"]["content"],
        "hello from live upstream"
    );
    assert_eq!(upstream.hits(), 4);

    let live_sse = client
        .post(proxy_url(addr, "/openai/v1/chat/completions"))
        .header("content-type", "application/json")
        .body(
            r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"live-sse"}]}"#,
        )
        .send()
        .await
        .expect("fork live sse");
    assert_eq!(live_sse.status(), 200);
    let sse_text = live_sse.text().await.expect("live sse body");
    assert!(
        sse_text.contains("Live"),
        "missing live SSE delta: {sse_text}"
    );
    assert!(
        sse_text.contains("[DONE]"),
        "missing live SSE done: {sse_text}"
    );
    assert_eq!(upstream.hits(), 5);

    tokio::time::sleep(Duration::from_millis(20)).await;
    let result = fork.shutdown().await.expect("shutdown fork");
    assert_eq!(result.replayed_steps, 1);
    assert_eq!(result.live_steps, 2);
    assert_eq!(result.cassette.interactions.len(), 3);
    assert_eq!(
        result
            .cassette
            .metadata
            .tags
            .get("forked_from")
            .map(String::as_str),
        Some("fork-source")
    );
    assert_eq!(
        result
            .cassette
            .metadata
            .tags
            .get("fork_step")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(result.cassette.metadata.name, "fork-session");
    assert_eq!(
        result.cassette.interactions[0].request.body,
        source.interactions[0].request.body
    );
    match &result.cassette.interactions[1].semantic {
        Some(SemanticStep::LlmCall(step)) => {
            assert_eq!(step.model, "gpt-4o");
            assert_eq!(
                step.output_text.as_deref(),
                Some("hello from live upstream")
            );
            assert!(step.cost_usd.is_some());
        }
        other => panic!("expected live json llm step, got {other:?}"),
    }
    match &result.cassette.interactions[2].semantic {
        Some(SemanticStep::LlmCall(step)) => {
            assert!(step.streaming);
            assert_eq!(step.output_text.as_deref(), Some("Live"));
        }
        other => panic!("expected live sse llm step, got {other:?}"),
    }
    assert!(result.cassette.interactions[2]
        .response
        .sse_events
        .as_ref()
        .is_some_and(|events| !events.is_empty()));
    assert_eq!(result.cassette.metadata.summary.total_interactions, 3);
    assert_eq!(result.cassette.metadata.summary.llm_calls, 3);

    assert!(output_path.exists());
    let reloaded = Cassette::load_from_path(&output_path).expect("reload forked cassette");
    assert_eq!(reloaded.interactions.len(), 3);
    assert_eq!(
        reloaded
            .metadata
            .tags
            .get("forked_from")
            .map(String::as_str),
        Some("fork-source")
    );
    assert_eq!(
        reloaded.metadata.tags.get("fork_step").map(String::as_str),
        Some("1")
    );

    upstream.shutdown();
}

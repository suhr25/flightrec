//! Integration tests for SSE capture, redaction, and timed replay.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::post;
use axum::Router;
use bytes::Bytes;
use flightrec_core::redact::{Redactor, REDACTED};
use flightrec_core::{Provider, SemanticStep, SseChunk};
use flightrec_proxy::{
    sse_response_stream, RecordConfig, RecordProxy, ReplayTimingMode, UpstreamRouter,
};
use tokio::sync::oneshot;

const STREAM_GAP: Duration = Duration::from_millis(120);

fn fixture_secret() -> String {
    // Split the prefix so the fixture is assembled at runtime.
    format!("{}{}", "sk-", "testfixturevalue1234567890ABCD")
}

struct MockSseUpstream {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl MockSseUpstream {
    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

fn openai_sse_events(include_secret: bool) -> Vec<String> {
    let first_delta = if include_secret {
        format!("Hel {}", fixture_secret())
    } else {
        "Hel".to_string()
    };
    vec![
        format!(
            "data: {{\"id\":\"chatcmpl-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{first_delta}\"}},\"finish_reason\":null}}]}}\n\n"
        ),
        "data: {\"id\":\"chatcmpl-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"},\"finish_reason\":null}]}\n\n"
            .to_string(),
        "data: {\"id\":\"chatcmpl-stream\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":8,\"completion_tokens\":2,\"total_tokens\":10}}\n\n"
            .to_string(),
        "data: [DONE]\n\n".to_string(),
    ]
}

async fn spawn_sse_upstream(include_secret: bool, gap: Duration) -> MockSseUpstream {
    let events = openai_sse_events(include_secret);
    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let events = events.clone();
            async move { delayed_sse_response(events, gap) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock sse");
    let addr = listener.local_addr().expect("mock sse addr");
    let (shutdown, shutdown_rx) = oneshot::channel();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("mock sse server");
    });
    MockSseUpstream {
        addr,
        shutdown: Some(shutdown),
    }
}

fn delayed_sse_response(events: Vec<String>, gap: Duration) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, Infallible>>(8);
    tokio::spawn(async move {
        for (index, event) in events.into_iter().enumerate() {
            if index > 0 && !gap.is_zero() {
                tokio::time::sleep(gap).await;
            }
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

async fn start_proxy(upstream: &str) -> flightrec_proxy::ProxyHandle {
    let mut router = UpstreamRouter::new();
    router.insert("/openai", upstream.to_string());
    let mut config = RecordConfig::new("127.0.0.1:0".parse().unwrap(), "sse-test");
    config.router = router;
    config.redactor = Redactor::default();
    RecordProxy::start(config).await.expect("start proxy")
}

fn proxy_url(addr: SocketAddr) -> String {
    format!("http://{addr}/openai/v1/chat/completions")
}

async fn collect_body(mut response: reqwest::Response) -> (Vec<u8>, Duration, Duration) {
    let started = Instant::now();
    let mut first_byte = None;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.expect("read chunk") {
        if first_byte.is_none() {
            first_byte = Some(started.elapsed());
        }
        body.extend_from_slice(&chunk);
    }
    (
        body,
        first_byte.unwrap_or_else(|| started.elapsed()),
        started.elapsed(),
    )
}

#[tokio::test]
async fn records_live_openai_sse_and_parses_semantic_step() {
    let upstream = spawn_sse_upstream(false, STREAM_GAP).await;
    let proxy = start_proxy(&upstream.url()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(proxy_url(proxy.local_addr()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("sse request");
    assert_eq!(response.status(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.contains("text/event-stream"),
        "unexpected content type {content_type}"
    );

    let (body, first_byte, total) = collect_body(response).await;
    let text = String::from_utf8(body).expect("utf8 sse");
    assert!(text.contains("Hel"), "client missed first delta: {text}");
    assert!(text.contains("lo"), "client missed second delta: {text}");
    assert!(text.contains("[DONE]"), "client missed done event: {text}");
    assert!(
        first_byte < STREAM_GAP,
        "first SSE chunk arrived too late for live passthrough: {first_byte:?}"
    );
    assert!(
        total >= STREAM_GAP,
        "stream finished before delayed upstream chunks: {total:?}"
    );

    let cassette = proxy.shutdown().await.expect("shutdown");
    assert_eq!(cassette.interactions.len(), 1);
    let interaction = &cassette.interactions[0];
    assert_eq!(interaction.provider, Provider::OpenAi);

    let events = interaction
        .response
        .sse_events
        .as_ref()
        .expect("sse events recorded");
    assert!(
        events.len() >= 4,
        "expected multi-chunk SSE recording, got {}",
        events.len()
    );
    assert!(
        events.iter().any(|event| event.offset_ms > 0),
        "expected non-zero SSE arrival offsets, got {events:?}"
    );
    assert!(
        events
            .windows(2)
            .all(|pair| pair[1].offset_ms >= pair[0].offset_ms),
        "SSE offsets should be monotonic: {events:?}"
    );

    match &interaction.semantic {
        Some(SemanticStep::LlmCall(step)) => {
            assert_eq!(step.model, "gpt-4o");
            assert!(step.streaming);
            assert_eq!(step.output_text.as_deref(), Some("Hello"));
            assert_eq!(step.finish_reason.as_deref(), Some("stop"));
            let usage = step.usage.as_ref().expect("stream usage");
            assert_eq!(usage.input_tokens, 8);
            assert_eq!(usage.output_tokens, 2);
            assert!(step.cost_usd.is_some(), "expected estimated stream cost");
        }
        other => panic!("expected openai llm step, got {other:?}"),
    }

    upstream.shutdown();
}

#[tokio::test]
async fn redacts_secrets_inside_sse_chunks() {
    let upstream = spawn_sse_upstream(true, Duration::ZERO).await;
    let proxy = start_proxy(&upstream.url()).await;
    let client = reqwest::Client::new();

    let response = client
        .post(proxy_url(proxy.local_addr()))
        .header("content-type", "application/json")
        .body(r#"{"model":"gpt-4o","stream":true,"messages":[{"role":"user","content":"hi"}]}"#)
        .send()
        .await
        .expect("sse request");
    let body = response.bytes().await.expect("live body");
    let live = String::from_utf8(body.to_vec()).expect("utf8");
    let secret = fixture_secret();
    assert!(
        live.contains(&secret),
        "downstream client should still receive the original secret"
    );

    let cassette = proxy.shutdown().await.expect("shutdown");
    let encoded = cassette.to_json_pretty().expect("cassette json");
    assert!(
        !encoded.contains(&secret),
        "cassette still contains SSE secret"
    );
    let events = cassette.interactions[0]
        .response
        .sse_events
        .as_ref()
        .expect("sse events");
    assert!(
        events.iter().any(|event| event.data.contains(REDACTED)),
        "expected redacted SSE chunk data, got {events:?}"
    );

    upstream.shutdown();
}

struct ReplayServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
}

impl ReplayServer {
    fn url(&self) -> String {
        format!("http://{}/sse", self.addr)
    }

    fn shutdown(mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

async fn spawn_replay_server(chunks: Vec<SseChunk>, timing: ReplayTimingMode) -> ReplayServer {
    let app = Router::new().route(
        "/sse",
        axum::routing::get(move || {
            let chunks = chunks.clone();
            async move { sse_response_stream(chunks, timing) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind replay");
    let addr = listener.local_addr().expect("replay addr");
    let (shutdown, shutdown_rx) = oneshot::channel();
    tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                let _ = shutdown_rx.await;
            })
            .await
            .expect("replay server");
    });
    ReplayServer {
        addr,
        shutdown: Some(shutdown),
    }
}

fn timed_chunks() -> Vec<SseChunk> {
    vec![
        SseChunk {
            offset_ms: 0,
            event: None,
            data: r#"{"choices":[{"delta":{"content":"Hel"}}]}"#.into(),
            id: None,
        },
        SseChunk {
            offset_ms: 120,
            event: None,
            data: r#"{"choices":[{"delta":{"content":"lo"}}]}"#.into(),
            id: None,
        },
        SseChunk {
            offset_ms: 240,
            event: None,
            data: "[DONE]".into(),
            id: None,
        },
    ]
}

async fn replay_elapsed(timing: ReplayTimingMode) -> (String, Duration) {
    let server = spawn_replay_server(timed_chunks(), timing).await;
    let client = reqwest::Client::new();
    let started = Instant::now();
    let response = client.get(server.url()).send().await.expect("replay");
    assert_eq!(response.status(), 200);
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    assert!(content_type.contains("text/event-stream"));
    let body = response.text().await.expect("replay body");
    let elapsed = started.elapsed();
    server.shutdown();
    (body, elapsed)
}

#[tokio::test]
async fn instant_replay_emits_all_chunks_without_recorded_delays() {
    let (body, elapsed) = replay_elapsed(ReplayTimingMode::Instant).await;
    assert!(body.contains("Hel"));
    assert!(body.contains("lo"));
    assert!(body.contains("[DONE]"));
    assert!(
        elapsed < Duration::from_millis(100),
        "instant replay took too long: {elapsed:?}"
    );
}

#[tokio::test]
async fn original_and_scaled_replay_respect_chunk_timing() {
    let (original_body, original_elapsed) = replay_elapsed(ReplayTimingMode::Original).await;
    assert!(original_body.contains("[DONE]"));
    assert!(
        original_elapsed >= Duration::from_millis(200),
        "original replay was faster than recorded delays: {original_elapsed:?}"
    );

    let (scaled_body, scaled_elapsed) = replay_elapsed(ReplayTimingMode::Scaled(2.0)).await;
    assert!(scaled_body.contains("[DONE]"));
    assert!(
        scaled_elapsed >= Duration::from_millis(80),
        "scaled replay ignored remaining delay: {scaled_elapsed:?}"
    );
    assert!(
        scaled_elapsed < original_elapsed,
        "2x replay should finish sooner than original: scaled={scaled_elapsed:?} original={original_elapsed:?}"
    );
}

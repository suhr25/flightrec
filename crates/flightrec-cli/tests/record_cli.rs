//! Integration tests for `flightrec record`.

use std::net::SocketAddr;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use flightrec_core::redact::REDACTED;
use flightrec_core::{BodyPayload, Cassette};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

const SECRET: &str = "sk-test-secret-1234567890abcd";

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    headers: std::collections::BTreeMap<String, String>,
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
    _method: Method,
    uri: Uri,
    headers: HeaderMap,
    _body: Bytes,
) -> impl IntoResponse {
    let mut captured_headers = std::collections::BTreeMap::new();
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
            path: uri.path().to_string(),
            headers: captured_headers,
        });

    let body = json!({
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
    });
    (
        [("content-type", "application/json")],
        serde_json::to_vec(&body).expect("json"),
    )
        .into_response()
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

fn child_script(exit_code: i32) -> String {
    format!(
        r#"
import json, os, sys, urllib.request
base = os.environ.get("OPENAI_BASE_URL", "")
proxy = os.environ.get("FLIGHTREC_PROXY_URL", "")
if not base.startswith("http://127.0.0.1:") or not base.endswith("/openai/v1"):
    sys.stderr.write("OPENAI_BASE_URL was not injected: %r\n" % base)
    sys.exit(3)
if not proxy.startswith("http://127.0.0.1:"):
    sys.stderr.write("FLIGHTREC_PROXY_URL was not injected: %r\n" % proxy)
    sys.exit(4)
req = urllib.request.Request(
    base.rstrip("/") + "/chat/completions",
    data=json.dumps({{
        "model": "gpt-4o",
        "messages": [{{"role": "user", "content": "hi"}}],
    }}).encode(),
    headers={{
        "Content-Type": "application/json",
        "Authorization": "Bearer " + os.environ["FLIGHTREC_TEST_API_KEY"],
    }},
    method="POST",
)
with urllib.request.urlopen(req, timeout=10) as resp:
    payload = json.loads(resp.read().decode())
if payload.get("choices", [{{}}])[0].get("message", {{}}).get("content") != "hello from openai":
    sys.stderr.write("unexpected upstream payload\n")
    sys.exit(5)
sys.exit({exit_code})
"#
    )
}

fn run_record(args: &[&str]) -> Output {
    flightrec()
        .arg("record")
        .args(args)
        .env("NO_COLOR", "1")
        .env("FLIGHTREC_TEST_API_KEY", SECRET)
        .output()
        .expect("run flightrec record")
}

async fn run_record_async(args: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        let borrowed: Vec<&str> = args.iter().map(String::as_str).collect();
        run_record(&borrowed)
    })
    .await
    .expect("record task")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_wraps_child_injects_env_redacts_and_saves_cassette() {
    let mock = spawn_mock().await;
    let dir = TempDir::new().unwrap();
    let output_path = dir.path().join("session.cassette.json");
    let script = child_script(0);

    let output = run_record_async(vec![
        "--output".into(),
        output_path.to_str().unwrap().to_string(),
        "--openai-upstream".into(),
        mock.url(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        script,
    ])
    .await;

    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );

    let err = stderr(&output);
    assert!(
        err.contains("recorded 1 step") && err.contains("1500 tokens") && err.contains("saved to"),
        "stderr should include a recording summary, got: {err}"
    );
    assert!(
        err.contains(output_path.to_str().unwrap()),
        "summary should include the output path, got: {err}"
    );

    assert!(output_path.exists(), "cassette file should be written");
    let cassette_json = std::fs::read_to_string(&output_path).expect("read cassette");
    let _: Value = serde_json::from_str(&cassette_json).expect("valid cassette JSON");
    assert!(
        !cassette_json.contains(SECRET),
        "cassette must not contain the raw API key"
    );

    let cassette = Cassette::load_from_path(&output_path).expect("load cassette");
    assert_eq!(cassette.metadata.name, "session.cassette");
    assert_eq!(cassette.interactions.len(), 1);
    assert_eq!(cassette.metadata.summary.total_tokens.total_tokens, 1500);
    let recorded_auth = cassette.interactions[0]
        .request
        .headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str());
    assert_eq!(recorded_auth, Some(REDACTED));
    match &cassette.interactions[0].request.body {
        BodyPayload::Json(value) => assert_eq!(value["model"], "gpt-4o"),
        other => panic!("expected json body, got {other:?}"),
    }

    let captured = mock.captured();
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].path, "/v1/chat/completions");
    assert_eq!(
        captured[0]
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str()),
        Some(format!("Bearer {SECRET}").as_str())
    );

    mock.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn record_propagates_child_exit_code() {
    let mock = spawn_mock().await;
    let dir = TempDir::new().unwrap();
    let output_path = dir.path().join("failed.cassette.json");
    let script = child_script(7);

    let output = run_record_async(vec![
        "--output".into(),
        output_path.to_str().unwrap().to_string(),
        "--openai-upstream".into(),
        mock.url(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        script,
    ])
    .await;

    assert_eq!(output.status.code(), Some(7));
    assert!(output_path.exists(), "cassette should still be saved");
    mock.shutdown();
}

#[test]
fn record_requires_output_path() {
    let output = run_record(&["--", "true"]);
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(
        err.contains("--output") || err.contains("required"),
        "stderr should mention the missing output path, got: {err}"
    );
}

#[test]
fn record_help_lists_record_flags() {
    let output = flightrec()
        .args(["record", "--help"])
        .output()
        .expect("run record --help");
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    for flag in [
        "--output",
        "--name",
        "--bind",
        "--openai-upstream",
        "--anthropic-upstream",
        "--gemini-upstream",
        "--mcp-upstream",
        "--default-upstream",
        "--no-redact",
        "--redact-header",
    ] {
        assert!(text.contains(flag), "help should list {flag}, got: {text}");
    }
}

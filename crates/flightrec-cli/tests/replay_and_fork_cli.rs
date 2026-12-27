//! Integration tests for `flightrec replay` and `flightrec fork`.

use std::net::SocketAddr;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, Uri};
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use flightrec_core::Cassette;
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::sync::oneshot;

const RECORDED_REPLY: &str = "hello from cassette";
const LIVE_REPLY: &str = "hello from live upstream";

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
}

#[derive(Clone, Default)]
struct MockState {
    hits: Arc<AtomicUsize>,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    reply: &'static str,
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

async fn spawn_mock(reply: &'static str) -> MockUpstream {
    let state = MockState {
        reply,
        ..MockState::default()
    };
    let hits = state.hits.clone();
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
        hits,
        captured,
        shutdown: Some(shutdown),
    }
}

async fn mock_handler(
    State(state): State<MockState>,
    _method: Method,
    uri: Uri,
    _headers: HeaderMap,
    _body: Bytes,
) -> impl IntoResponse {
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .captured
        .lock()
        .expect("mock lock")
        .push(CapturedRequest {
            path: uri.path().to_string(),
        });

    let body = json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": state.reply},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 10,
            "completion_tokens": 4,
            "total_tokens": 14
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

fn chat_script(user: &str, expected: &str, exit_code: i32) -> String {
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
        "messages": [{{"role": "user", "content": {user:?}}}],
    }}).encode(),
    headers={{"Content-Type": "application/json"}},
    method="POST",
)
with urllib.request.urlopen(req, timeout=10) as resp:
    payload = json.loads(resp.read().decode())
content = payload.get("choices", [{{}}])[0].get("message", {{}}).get("content")
if content != {expected:?}:
    sys.stderr.write("unexpected payload: %r\n" % content)
    sys.exit(5)
sys.exit({exit_code})
"#
    )
}

fn unmatched_script() -> String {
    r#"
import json, os, sys, urllib.error, urllib.request
base = os.environ.get("OPENAI_BASE_URL", "")
req = urllib.request.Request(
    base.rstrip("/") + "/embeddings",
    data=json.dumps({"model": "gpt-4o", "input": "nope"}).encode(),
    headers={"Content-Type": "application/json"},
    method="POST",
)
try:
    urllib.request.urlopen(req, timeout=10)
except urllib.error.HTTPError:
    sys.exit(0)
sys.stderr.write("expected unmatched request to fail\n")
sys.exit(5)
"#
    .to_string()
}

fn fork_script() -> String {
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

def chat(content):
    req = urllib.request.Request(
        base.rstrip("/") + "/chat/completions",
        data=json.dumps({{
            "model": "gpt-4o",
            "messages": [{{"role": "user", "content": content}}],
        }}).encode(),
        headers={{"Content-Type": "application/json"}},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        payload = json.loads(resp.read().decode())
        replayed = resp.headers.get("x-flightrec-replayed")
    return payload.get("choices", [{{}}])[0].get("message", {{}}).get("content"), replayed

first, replayed = chat("first")
if first != {recorded:?}:
    sys.stderr.write("unexpected replayed payload: %r\n" % first)
    sys.exit(5)
if replayed != "true":
    sys.stderr.write("step 0 was not replayed from the cassette\n")
    sys.exit(6)
second, live_replayed = chat("live")
if second != {live:?}:
    sys.stderr.write("unexpected live payload: %r\n" % second)
    sys.exit(7)
if live_replayed == "true":
    sys.stderr.write("step 1 was replayed instead of forwarded live\n")
    sys.exit(8)
sys.exit(0)
"#,
        recorded = RECORDED_REPLY,
        live = LIVE_REPLY,
    )
}

fn run_flightrec(args: &[&str]) -> Output {
    flightrec()
        .args(args)
        .env("NO_COLOR", "1")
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

async fn record_cassette(
    dir: &TempDir,
    mock: &MockUpstream,
    user: &str,
    reply: &str,
) -> std::path::PathBuf {
    let output_path = dir.path().join("source.cassette.json");
    let script = chat_script(user, reply, 0);
    let output = run_flightrec_async(vec![
        "record".into(),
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
        "record failed, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );
    output_path
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_wraps_child_offline_and_returns_recorded_response() {
    let mock = spawn_mock(RECORDED_REPLY).await;
    let dir = TempDir::new().unwrap();
    let cassette_path = record_cassette(&dir, &mock, "hello", RECORDED_REPLY).await;
    assert_eq!(mock.hits(), 1);

    let unused_live = spawn_mock(LIVE_REPLY).await;
    let script = chat_script("hello", RECORDED_REPLY, 0);
    let output = run_flightrec_async(vec![
        "replay".into(),
        cassette_path.to_str().unwrap().to_string(),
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
        err.contains("replayed 1 step")
            && err.contains("0 unmatched misses")
            && err.contains("1 total step"),
        "stderr should include a replay summary, got: {err}"
    );
    assert_eq!(
        mock.hits(),
        1,
        "replay must not call the original recording upstream"
    );
    assert_eq!(
        unused_live.hits(),
        0,
        "replay must stay offline and never contact a live upstream"
    );

    mock.shutdown();
    unused_live.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_fail_on_miss_exits_one_for_unmatched_request() {
    let mock = spawn_mock(RECORDED_REPLY).await;
    let dir = TempDir::new().unwrap();
    let cassette_path = record_cassette(&dir, &mock, "hello", RECORDED_REPLY).await;

    let output = run_flightrec_async(vec![
        "replay".into(),
        cassette_path.to_str().unwrap().to_string(),
        "--fail-on-miss".into(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        unmatched_script(),
    ])
    .await;

    assert_eq!(
        output.status.code(),
        Some(1),
        "expected fail-on-miss exit 1, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );
    let err = stderr(&output);
    assert!(
        err.contains("unmatched miss"),
        "stderr should report the unmatched miss, got: {err}"
    );
    assert_eq!(
        mock.hits(),
        1,
        "replay miss must not contact a live upstream"
    );

    mock.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fork_replays_prefix_then_records_live_step() {
    let record_mock = spawn_mock(RECORDED_REPLY).await;
    let dir = TempDir::new().unwrap();
    let cassette_path = record_cassette(&dir, &record_mock, "first", RECORDED_REPLY).await;
    assert_eq!(record_mock.hits(), 1);
    record_mock.shutdown();

    let live_mock = spawn_mock(LIVE_REPLY).await;
    let output_path = dir.path().join("forked.cassette.json");
    let output = run_flightrec_async(vec![
        "fork".into(),
        cassette_path.to_str().unwrap().to_string(),
        "--at".into(),
        "1".into(),
        "--output".into(),
        output_path.to_str().unwrap().to_string(),
        "--openai-upstream".into(),
        live_mock.url(),
        "--".into(),
        "python3".into(),
        "-c".into(),
        fork_script(),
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
        err.contains("replayed 1 step") && err.contains("1 live step") && err.contains("saved to"),
        "stderr should include a fork summary, got: {err}"
    );
    assert!(
        err.contains(output_path.to_str().unwrap()),
        "summary should include the output path, got: {err}"
    );
    assert_eq!(
        live_mock.hits(),
        1,
        "mock upstream must be called only for the live step, got {:?}",
        live_mock.captured()
    );
    assert_eq!(live_mock.captured()[0].path, "/v1/chat/completions");

    assert!(
        output_path.exists(),
        "forked cassette file should be written"
    );
    let cassette_json = std::fs::read_to_string(&output_path).expect("read cassette");
    let _: Value = serde_json::from_str(&cassette_json).expect("valid cassette JSON");
    let cassette = Cassette::load_from_path(&output_path).expect("load forked cassette");
    assert_eq!(cassette.interactions.len(), 2);
    assert_eq!(
        cassette
            .metadata
            .tags
            .get("forked_from")
            .map(String::as_str),
        Some("source.cassette")
    );
    assert_eq!(
        cassette.metadata.tags.get("fork_step").map(String::as_str),
        Some("1")
    );
    match &cassette.interactions[0].response.body {
        flightrec_core::BodyPayload::Json(value) => {
            assert_eq!(value["choices"][0]["message"]["content"], RECORDED_REPLY);
        }
        other => panic!("expected replayed json body, got {other:?}"),
    }
    match &cassette.interactions[1].response.body {
        flightrec_core::BodyPayload::Json(value) => {
            assert_eq!(value["choices"][0]["message"]["content"], LIVE_REPLY);
        }
        other => panic!("expected live json body, got {other:?}"),
    }

    live_mock.shutdown();
}

#[test]
fn replay_help_lists_replay_flags() {
    let output = flightrec()
        .args(["replay", "--help"])
        .output()
        .expect("run replay --help");
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    for flag in [
        "--match-mode",
        "--timing",
        "--speed",
        "--bind",
        "--fail-on-miss",
        "--strict",
    ] {
        assert!(text.contains(flag), "help should list {flag}, got: {text}");
    }
}

#[test]
fn fork_requires_at_and_output() {
    let output = run_flightrec(&["fork", "session.cassette.json", "--", "true"]);
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(
        err.contains("--at") || err.contains("--output") || err.contains("required"),
        "stderr should mention the missing fork flags, got: {err}"
    );
}

#[test]
fn fork_help_lists_fork_flags() {
    let output = flightrec()
        .args(["fork", "--help"])
        .output()
        .expect("run fork --help");
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(&output),
        stderr(&output)
    );
    let text = stdout(&output);
    for flag in [
        "--at",
        "--output",
        "--name",
        "--match-mode",
        "--timing",
        "--speed",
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

//! Integration tests for `flightrec inspect`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::{Command, Output};

use chrono::{TimeZone, Utc};
use flightrec_core::{
    BodyPayload, Cassette, Interaction, LlmStep, Provider, RecordedRequest, RecordedResponse,
    SemanticStep,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn flightrec() -> Command {
    Command::new(env!("CARGO_BIN_EXE_flightrec"))
}

fn sample_cassette() -> Cassette {
    let mut cassette = Cassette::new("demo-run", vec!["flightrec".into(), "inspect".into()]);
    cassette.metadata.id = "cassette-cli-id".into();
    cassette.metadata.created_at = Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap();
    cassette.push_interaction(Interaction {
        index: 0,
        id: "interaction-0".into(),
        timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
        offset_ms: 0,
        duration_ms: 42,
        provider: Provider::OpenAi,
        request: RecordedRequest {
            method: "POST".into(),
            url: "https://api.example.test/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: BodyPayload::Json(json!({
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": "hello"}]
            })),
        },
        response: RecordedResponse {
            status: 200,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: BodyPayload::Json(json!({"ok": true, "text": "lookup complete"})),
            sse_events: None,
        },
        semantic: Some(SemanticStep::LlmCall(LlmStep {
            provider: Provider::OpenAi,
            model: "gpt-4o".into(),
            system_prompt: None,
            messages_count: 1,
            tool_definitions: vec!["lookup".into()],
            tool_calls: vec![],
            output_text: Some("lookup complete".into()),
            finish_reason: Some("stop".into()),
            usage: Some(flightrec_core::pricing::TokenUsage {
                input_tokens: 12,
                output_tokens: 4,
                cached_input_tokens: 0,
                total_tokens: 16,
            }),
            cost_usd: Some(0.0012),
            streaming: false,
        })),
    });
    cassette
}

fn write_cassette(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("demo.cassette.json");
    sample_cassette()
        .save_to_path(&path)
        .expect("write cassette");
    path
}

fn run_inspect(args: &[&str]) -> Output {
    flightrec()
        .arg("inspect")
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("run flightrec inspect")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

#[test]
fn inspect_terminal_format_prints_summary() {
    let dir = TempDir::new().unwrap();
    let path = write_cassette(&dir);
    let output = run_inspect(&[path.to_str().unwrap(), "--color", "never"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Cassette  demo-run"));
    assert!(text.contains("Total steps"));
    assert!(text.contains("gpt-4o"));
    assert!(!text.contains('\u{1b}'));
}

#[test]
fn inspect_markdown_format_prints_tables() {
    let dir = TempDir::new().unwrap();
    let path = write_cassette(&dir);
    let output = run_inspect(&[
        path.to_str().unwrap(),
        "--format",
        "markdown",
        "--color",
        "never",
    ]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("# Cassette: demo-run"));
    assert!(text.contains("| Field | Value |"));
    assert!(text.contains("| Total steps | 1 |"));
    assert!(text.contains("gpt-4o"));
}

#[test]
fn inspect_json_format_emits_valid_json() {
    let dir = TempDir::new().unwrap();
    let path = write_cassette(&dir);
    let output = run_inspect(&[path.to_str().unwrap(), "--format", "json"]);
    assert_success(&output);
    let value: Value = serde_json::from_str(&stdout(&output)).expect("valid JSON");
    assert_eq!(value["name"], "demo-run");
    assert_eq!(value["total_steps"], 1);
    assert_eq!(value["steps"][0]["model_or_method"], "gpt-4o");
}

#[test]
fn inspect_step_zero_prints_detail() {
    let dir = TempDir::new().unwrap();
    let path = write_cassette(&dir);
    let output = run_inspect(&[path.to_str().unwrap(), "--step", "0", "--color", "never"]);
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("Step"));
    assert!(text.contains("Request headers"));
    assert!(text.contains("content-type: application/json"));
    assert!(text.contains("Request body"));
    assert!(text.contains("hello"));
    assert!(text.contains("Response body"));
    assert!(text.contains("lookup complete"));
    assert!(text.contains("Semantic step"));
    assert!(text.contains("gpt-4o"));
    assert!(text.contains("Cost USD"));
}

#[test]
fn inspect_step_out_of_range_exits_with_error() {
    let dir = TempDir::new().unwrap();
    let path = write_cassette(&dir);
    let output = run_inspect(&[path.to_str().unwrap(), "--step", "99"]);
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(
        err.contains("out of range") || err.contains("step 99"),
        "stderr should explain the missing step, got: {err}"
    );
}

#[test]
fn inspect_missing_file_exits_with_clear_error() {
    let dir = TempDir::new().unwrap();
    let missing = dir.path().join("missing.cassette.json");
    let output = run_inspect(&[missing.to_str().unwrap()]);
    assert_ne!(output.status.code(), Some(0));
    let err = stderr(&output);
    assert!(
        err.contains("error:") && err.contains("missing.cassette.json"),
        "stderr should name the missing cassette, got: {err}"
    );
}

#[test]
fn inspect_help_lists_inspect_flags() {
    let output = flightrec()
        .args(["inspect", "--help"])
        .output()
        .expect("run inspect --help");
    assert_success(&output);
    let text = stdout(&output);
    assert!(text.contains("--format"));
    assert!(text.contains("--step"));
    assert!(text.contains("--show-bodies"));
    assert!(text.contains("--max-preview"));
}

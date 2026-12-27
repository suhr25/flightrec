//! Integration tests for `flightrec diff`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use chrono::{TimeZone, Utc};
use flightrec_core::{
    BodyPayload, Cassette, Interaction, LlmStep, Provider, RecordedRequest, RecordedResponse,
    SemanticStep, ToolCall,
};
use serde_json::{json, Value};
use tempfile::TempDir;

fn flightrec() -> Command {
    Command::new(env!("CARGO_BIN_EXE_flightrec"))
}

fn llm_interaction(
    index: usize,
    model: &str,
    tools: &[&str],
    cost_usd: f64,
    duration_ms: u64,
    status: u16,
) -> Interaction {
    Interaction {
        index,
        id: format!("interaction-{index}"),
        timestamp: Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap(),
        offset_ms: index as u64 * 10,
        duration_ms,
        provider: Provider::OpenAi,
        request: RecordedRequest {
            method: "POST".into(),
            url: "https://api.example.test/v1/chat/completions".into(),
            path: "/v1/chat/completions".into(),
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: BodyPayload::Json(json!({
                "model": model,
                "messages": [{"role": "user", "content": "hello"}]
            })),
        },
        response: RecordedResponse {
            status,
            headers: BTreeMap::from([("content-type".into(), "application/json".into())]),
            body: BodyPayload::Json(json!({"ok": status < 400})),
            sse_events: None,
        },
        semantic: Some(SemanticStep::LlmCall(LlmStep {
            provider: Provider::OpenAi,
            model: model.into(),
            system_prompt: None,
            messages_count: 1,
            tool_definitions: tools.iter().map(|name| (*name).to_string()).collect(),
            tool_calls: tools
                .iter()
                .map(|name| ToolCall {
                    id: None,
                    name: (*name).into(),
                    arguments: json!({}),
                })
                .collect(),
            output_text: Some("ok".into()),
            finish_reason: Some("stop".into()),
            usage: Some(flightrec_core::pricing::TokenUsage {
                input_tokens: 12,
                output_tokens: 4,
                cached_input_tokens: 0,
                total_tokens: 16,
            }),
            cost_usd: Some(cost_usd),
            streaming: false,
        })),
    }
}

fn cassette(name: &str, interactions: Vec<Interaction>) -> Cassette {
    let mut cassette = Cassette::new(name, vec!["flightrec".into(), "diff".into()]);
    cassette.metadata.id = format!("{name}-id");
    cassette.metadata.created_at = Utc.with_ymd_and_hms(2026, 4, 1, 12, 0, 0).unwrap();
    for interaction in interactions {
        cassette.push_interaction(interaction);
    }
    cassette
}

fn baseline_cassette() -> Cassette {
    cassette(
        "baseline",
        vec![llm_interaction(0, "gpt-4o", &["lookup"], 0.010, 40, 200)],
    )
}

fn write_cassette(dir: &TempDir, name: &str, cassette: &Cassette) -> PathBuf {
    let path = dir.path().join(name);
    cassette.save_to_path(&path).expect("write cassette");
    path
}

fn run_diff(args: &[&str]) -> Output {
    flightrec()
        .arg("diff")
        .args(args)
        .env("NO_COLOR", "1")
        .output()
        .expect("run flightrec diff")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_exit(output: &Output, code: i32) {
    assert_eq!(
        output.status.code(),
        Some(code),
        "expected exit {code}, status={:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        stdout(output),
        stderr(output)
    );
}

fn identical_paths(dir: &TempDir) -> (PathBuf, PathBuf) {
    let interactions = vec![llm_interaction(0, "gpt-4o", &["lookup"], 0.010, 40, 200)];
    let baseline = write_cassette(
        dir,
        "baseline.cassette.json",
        &cassette("baseline", interactions.clone()),
    );
    let candidate = write_cassette(
        dir,
        "candidate.cassette.json",
        &cassette("candidate", interactions),
    );
    (baseline, candidate)
}

#[test]
fn identical_cassettes_pass_in_terminal_markdown_and_json() {
    let dir = TempDir::new().unwrap();
    let (baseline, candidate) = identical_paths(&dir);

    for format in ["terminal", "markdown", "json"] {
        let output = run_diff(&[
            baseline.to_str().unwrap(),
            candidate.to_str().unwrap(),
            "--format",
            format,
            "--color",
            "never",
        ]);
        assert_exit(&output, 0);
        let text = stdout(&output);
        match format {
            "terminal" => {
                assert!(text.contains("TRAJECTORY DIFF: PASS"));
                assert!(text.contains("baseline  ->  candidate"));
                assert!(!text.contains('\u{1b}'));
            }
            "markdown" => {
                assert!(text.contains("# Trajectory diff: PASS"));
                assert!(text.contains("| Metric | Baseline | Candidate | Delta |"));
            }
            "json" => {
                let value: Value = serde_json::from_str(&text).expect("valid JSON");
                assert_eq!(value["passed"], true);
                assert_eq!(value["baseline_name"], "baseline");
                assert_eq!(value["candidate_name"], "candidate");
                assert_eq!(value["step_delta"], 0);
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn extra_tool_call_with_fail_on_tool_drift_exits_one() {
    let dir = TempDir::new().unwrap();
    let baseline = write_cassette(&dir, "baseline.cassette.json", &baseline_cassette());
    let candidate = write_cassette(
        &dir,
        "candidate.cassette.json",
        &cassette(
            "candidate",
            vec![llm_interaction(
                0,
                "gpt-4o",
                &["lookup", "search"],
                0.010,
                40,
                200,
            )],
        ),
    );

    let output = run_diff(&[
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--fail-on-tool-drift",
        "--color",
        "never",
    ]);
    assert_exit(&output, 1);
    let text = stdout(&output);
    assert!(
        text.contains("TRAJECTORY DIFF: FAIL") && text.contains("fail_on_tool_drift"),
        "stdout should report the tool-drift regression, got: {text}"
    );
}

#[test]
fn candidate_exceeding_max_steps_exits_one() {
    let dir = TempDir::new().unwrap();
    let baseline = write_cassette(&dir, "baseline.cassette.json", &baseline_cassette());
    let candidate = write_cassette(
        &dir,
        "candidate.cassette.json",
        &cassette(
            "candidate",
            vec![
                llm_interaction(0, "gpt-4o", &["lookup"], 0.010, 40, 200),
                llm_interaction(1, "gpt-4o", &[], 0.004, 20, 200),
            ],
        ),
    );

    let output = run_diff(&[
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--max-steps",
        "1",
        "--color",
        "never",
    ]);
    assert_exit(&output, 1);
    let text = stdout(&output);
    assert!(
        text.contains("TRAJECTORY DIFF: FAIL") && text.contains("max_steps"),
        "stdout should report the max-steps regression, got: {text}"
    );
}

#[test]
fn candidate_exceeding_max_cost_delta_pct_exits_one() {
    let dir = TempDir::new().unwrap();
    let baseline = write_cassette(&dir, "baseline.cassette.json", &baseline_cassette());
    let candidate = write_cassette(
        &dir,
        "candidate.cassette.json",
        &cassette(
            "candidate",
            vec![llm_interaction(0, "gpt-4o", &["lookup"], 0.020, 40, 200)],
        ),
    );

    let output = run_diff(&[
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--max-cost-delta-pct",
        "10",
        "--color",
        "never",
    ]);
    assert_exit(&output, 1);
    let text = stdout(&output);
    assert!(
        text.contains("TRAJECTORY DIFF: FAIL") && text.contains("max_cost_increase_pct"),
        "stdout should report the cost-increase regression, got: {text}"
    );
}

#[test]
fn output_flag_writes_markdown_report() {
    let dir = TempDir::new().unwrap();
    let (baseline, candidate) = identical_paths(&dir);
    let report = dir.path().join("diff.md");

    let output = run_diff(&[
        baseline.to_str().unwrap(),
        candidate.to_str().unwrap(),
        "--format",
        "markdown",
        "--output",
        report.to_str().unwrap(),
        "--color",
        "never",
    ]);
    assert_exit(&output, 0);

    let written = fs::read_to_string(&report).expect("read markdown report");
    assert!(written.contains("# Trajectory diff: PASS"));
    assert!(written.contains("| Metric | Baseline | Candidate | Delta |"));
    assert!(written.contains("## Regressions"));
    assert!(written.ends_with('\n'));
    assert_eq!(written, stdout(&output));
}

#[test]
fn missing_file_exits_two() {
    let dir = TempDir::new().unwrap();
    let baseline = write_cassette(&dir, "baseline.cassette.json", &baseline_cassette());
    let missing = dir.path().join("missing.cassette.json");

    let output = run_diff(&[baseline.to_str().unwrap(), missing.to_str().unwrap()]);
    assert_exit(&output, 2);
    let err = stderr(&output);
    assert!(
        err.contains("error:") && err.contains("missing.cassette.json"),
        "stderr should name the missing cassette, got: {err}"
    );
}

#[test]
fn diff_help_lists_ci_gate_flags() {
    let output = flightrec()
        .args(["diff", "--help"])
        .output()
        .expect("run diff --help");
    assert_exit(&output, 0);
    let text = stdout(&output);
    for flag in [
        "--format",
        "--output",
        "--max-cost-delta-pct",
        "--max-cost-usd",
        "--max-steps",
        "--max-latency-delta-pct",
        "--fail-on-tool-drift",
        "--fail-on-model-change",
        "--fail-on-new-errors",
        "--strict",
    ] {
        assert!(text.contains(flag), "help should list {flag}, got: {text}");
    }
}

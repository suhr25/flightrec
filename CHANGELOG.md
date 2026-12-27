# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - 2026-12-27

Initial release of `flightrec`, a local HTTP/SSE proxy and CLI for recording, replaying, forking, and diffing LLM and MCP traffic.

### Added

#### `flightrec-core`

- Versioned cassette schema (`schema_version` 1) with pretty JSON serialization, request/response bodies, SSE chunks, and semantic steps.
- Automatic redaction of default auth headers, sensitive query parameters, JSON keys, and common API-key patterns.
- Protocol parsers for the OpenAI Chat Completions / Responses API, the Anthropic Messages API, the Google Gemini `generateContent` API, and MCP JSON-RPC.
- Strict, fuzzy, and sequential replay matchers.
- Built-in model pricing catalog and token cost estimator.
- Trajectory diff engine with CI regression checks for cost, steps, latency, tool drift, model changes, and new errors.
- Terminal, Markdown, and JSON formatters for cassette inspection and diffs.
- Structured error types and diagnostic formatting.

#### `flightrec-proxy`

- Async HTTP record proxy with prefix routing for `/openai`, `/anthropic`, `/gemini`, and `/mcp`, plus optional default and per-request upstream overrides.
- SSE streaming capture and timed replay (`instant`, `original`, `scaled`).
- Offline replay server that serves recorded responses and reports unmatched requests.
- Hybrid step-N fork proxy that replays a cassette prefix, then records live upstream traffic.

#### `flightrec-cli`

- `flightrec inspect` for cassette summaries and per-step detail.
- `flightrec record` to capture live traffic, optionally wrapping a child process and injecting `FLIGHTREC_PROXY_URL`, `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL`, `GEMINI_BASE_URL`, and `MCP_SERVER_URL`.
- `flightrec replay` for offline playback with match mode, SSE timing, `--fail-on-miss`, and `--strict`.
- `flightrec fork` for step-N hybrid sessions.
- `flightrec diff` with Markdown/JSON output and CI gates (`--max-cost-delta-pct`, `--max-cost-usd`, `--max-steps`, `--max-latency-delta-pct`, `--fail-on-tool-drift`, `--fail-on-model-change`, `--fail-on-new-errors`, `--strict`).
- Exit codes `0` (success), `1` (regression or check failure), and `2` (usage or runtime error).

#### CI and release tooling

- GitHub Actions CI for `cargo fmt`, `cargo clippy`, and `cargo test`.
- Composite `action.yml` that runs `flightrec diff` and exposes `report-path` and `passed`.
- Multi-platform release workflow for Linux, macOS, and Windows archives with SHA256 checksums.
- Local demo script at `examples/run_demo.sh` that exercises record, inspect, replay, fork, and diff against a mock upstream.

[0.1.0]: https://github.com/suhr25/flightrec/releases/tag/v0.1.0

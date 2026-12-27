# flightrec

Record, inspect, replay, fork, and diff LLM and MCP HTTP/SSE traffic.

[![CI](https://github.com/suhr25/flightrec/actions/workflows/ci.yml/badge.svg)](https://github.com/suhr25/flightrec/actions/workflows/ci.yml)
[![License: MIT / Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue.svg)](#license)

`flightrec` sits between an agent or SDK and its upstream APIs. It records each request and response into a redacted cassette, then replays that cassette offline, forks a live session at step N, and diffs two trajectories in CI.

## Overview

Agent runs that call the OpenAI Chat Completions / Responses API, the Anthropic Messages API, the Google Gemini API, or MCP JSON-RPC servers are hard to reproduce. Network timing, streaming chunks, tool-call order, and token cost all move between runs. `flightrec` captures that traffic through a local HTTP proxy, writes a versioned JSON cassette, and gives you four workflows on top of the recording:

- **Deterministic record.** Wrap a process or point SDKs at the proxy. Secrets in headers, query strings, and JSON bodies are redacted before the cassette is written.
- **Offline replay.** Serve the recorded responses with no live upstream. Matchers can be strict, fuzzy, or sequential. SSE chunks can replay instantly or with the original timing.
- **Step-N live fork.** Replay the first N steps from a cassette, then forward later requests to live upstreams and record the hybrid session.
- **CI trajectory regression diffing.** Compare a baseline cassette with a candidate, emit Markdown or JSON, and fail the job when cost, latency, step count, tool sequence, model, or error gates trip.

The proxy is language-agnostic. Python, TypeScript, Rust, and any other HTTP client work without code changes once the SDK base-URL environment variables point at `flightrec`.

## Architecture

```mermaid
flowchart LR
    Agent["Agent / SDK<br/>Python, TypeScript, Rust, ..."]
    Proxy["flightrec proxy<br/>record / replay / fork"]
    Cassette["Redacted cassette<br/>JSON schema v1"]
    OpenAI["OpenAI Chat Completions / Responses API"]
    Anthropic["Anthropic Messages API"]
    Gemini["Google Gemini API"]
    MCP["MCP JSON-RPC"]
    Replay["Offline replay"]
    Fork["Step-N live fork"]
    Diff["CI trajectory diff"]

    Agent -->|"OPENAI_BASE_URL<br/>ANTHROPIC_BASE_URL<br/>GEMINI_BASE_URL<br/>MCP_SERVER_URL"| Proxy
    Proxy --> OpenAI
    Proxy --> Anthropic
    Proxy --> Gemini
    Proxy --> MCP
    Proxy -->|"record / fork"| Cassette
    Cassette --> Replay
    Cassette --> Fork
    Cassette --> Diff
    Replay -->|"recorded responses"| Agent
    Fork -->|"prefix from cassette, then live"| Agent
```

Incoming paths are routed by prefix:

| Prefix | Default upstream |
| --- | --- |
| `/openai` | `https://api.openai.com` |
| `/anthropic` | `https://api.anthropic.com` |
| `/gemini` | `https://generativelanguage.googleapis.com` |
| `/mcp` | none; set `--mcp-upstream` |

The proxy strips the prefix before forwarding. A request to `/openai/v1/chat/completions` is sent to `{openai-upstream}/v1/chat/completions`. Override any origin with `--openai-upstream`, `--anthropic-upstream`, `--gemini-upstream`, `--mcp-upstream`, or `--default-upstream`. A single request can also set the `X-Flightrec-Upstream` header.

When `flightrec` wraps a child command it injects:

| Variable | Value |
| --- | --- |
| `FLIGHTREC_PROXY_URL` | `http://127.0.0.1:<port>` |
| `OPENAI_BASE_URL` | `http://127.0.0.1:<port>/openai/v1` |
| `ANTHROPIC_BASE_URL` | `http://127.0.0.1:<port>/anthropic` |
| `GEMINI_BASE_URL` | `http://127.0.0.1:<port>/gemini` |
| `MCP_SERVER_URL` | `http://127.0.0.1:<port>/mcp` |

## Features

- Multi-provider semantic parsing for the OpenAI Chat Completions / Responses API, the Anthropic Messages API, the Google Gemini `generateContent` / `streamGenerateContent` API, and MCP JSON-RPC.
- SSE streaming capture with timed replay (`instant`, `original`, or `scaled` by `--speed`).
- Automatic secret redaction of default auth headers, sensitive query parameters, JSON keys, and common API-key patterns. Extra headers can be added with `--redact-header`. Disable with `--no-redact`.
- Strict, fuzzy, and sequential replay matching. `--strict` on `replay` is shorthand for `--match-mode strict --fail-on-miss`.
- Step-N hybrid fork: `--at N` replays steps `0..N` from the source cassette, then records live traffic.
- CI regression gates on `flightrec diff`, with terminal, Markdown, and JSON reports.
- Token usage and estimated USD cost from a built-in pricing catalog for major OpenAI, Anthropic, and Google Gemini models.

## Installation

From a clone of this repository:

```bash
cargo install --path crates/flightrec-cli
```

Prebuilt binaries for Linux, macOS, and Windows are published on [GitHub Releases](https://github.com/suhr25/flightrec/releases). Download the archive for your target, verify the SHA256 checksum, and put `flightrec` on your `PATH`.

The workspace `rust-version` is 1.75. Building from source needs a current stable toolchain when a locked dependency requires a newer Cargo.

## Quickstart

The commands below match the CLI. A self-contained local run that needs no API keys is in [`examples/run_demo.sh`](examples/run_demo.sh).

Record a wrapped process. The child inherits the injected base URLs, and `flightrec` exits with the child's status:

```bash
flightrec record --output session.cassette.json -- python my_agent.py
```

Point a mock or local server at the recorder with `--openai-upstream`:

```bash
flightrec record --output session.cassette.json --openai-upstream http://127.0.0.1:8080 -- python my_agent.py
```

Inspect the cassette, optionally one zero-based step:

```bash
flightrec inspect session.cassette.json
flightrec inspect session.cassette.json --format json
flightrec inspect session.cassette.json --step 0 --show-bodies
```

Replay offline. The wrapped process talks to the replay proxy; no live upstream is contacted:

```bash
flightrec replay session.cassette.json -- python my_agent.py
flightrec replay session.cassette.json --strict -- python my_agent.py
```

Fork at step 1: replay step 0 from the cassette, then send later requests to the live upstream and save a new cassette:

```bash
flightrec fork session.cassette.json --at 1 --output forked.cassette.json -- python my_agent.py
```

Diff two cassettes. Exit `0` means every enabled gate passed; exit `1` means a regression:

```bash
flightrec diff baseline.cassette.json candidate.cassette.json
flightrec diff baseline.cassette.json candidate.cassette.json --format markdown --output flightrec-diff.md --strict
```

Standalone proxy mode (no child command) binds `127.0.0.1:8787`, prints `export` hints for the variables above, and runs until Ctrl-C:

```bash
flightrec record --output session.cassette.json
flightrec replay session.cassette.json
flightrec fork session.cassette.json --at 1 --output forked.cassette.json
```

## CLI reference

Global flags: `--color <auto|always|never>` and `--verbose` / `-v`.

Exit codes: `0` success, `1` regression or check failure, `2` usage or runtime error. When `record`, `replay`, or `fork` wrap a child, they otherwise propagate the child's status. `replay --fail-on-miss` (and `replay --strict`) exit `1` if any unmatched request occurred.

### `flightrec inspect`

```text
flightrec inspect <CASSETTE> [--format <terminal|markdown|json>] [--step <INDEX>] [--show-bodies] [--max-preview <CHARS>]
```

`--format` defaults to `terminal`. `--max-preview` defaults to `240`.

### `flightrec record`

```text
flightrec record --output <FILE> [OPTIONS] [-- <COMMAND>...]
```

| Flag | Meaning |
| --- | --- |
| `--output` / `-o <FILE>` | Cassette path (required) |
| `--name <NAME>` | Metadata name; defaults to the output file stem |
| `--bind <ADDR>` | Listen address. Default `127.0.0.1:0` with a child, `127.0.0.1:8787` standalone |
| `--openai-upstream <URL>` | Override the OpenAI origin |
| `--anthropic-upstream <URL>` | Override the Anthropic origin |
| `--gemini-upstream <URL>` | Override the Gemini origin |
| `--mcp-upstream <URL>` | MCP origin (`/mcp` has no public default) |
| `--default-upstream <URL>` | Fallback when no prefix matches |
| `--no-redact` | Disable default secret redaction |
| `--redact-header <HEADER>` | Extra header to redact; repeatable |

### `flightrec replay`

```text
flightrec replay <CASSETTE> [OPTIONS] [-- <COMMAND>...]
```

| Flag | Meaning |
| --- | --- |
| `--match-mode <strict\|fuzzy\|sequential>` | Default `fuzzy` |
| `--timing <instant\|original\|scaled>` | SSE timing; default `instant` |
| `--speed <FACTOR>` | Used with `--timing scaled`; default `1.0`; `2.0` is twice as fast |
| `--bind <ADDR>` | Same defaults as `record` |
| `--fail-on-miss` | Exit `1` if any unmatched request occurred |
| `--strict` | Shorthand for `--match-mode strict --fail-on-miss` |

Successful replayed responses include `x-flightrec-replayed: true` and `x-flightrec-step-index`.

### `flightrec fork`

```text
flightrec fork <CASSETTE> --at <STEP> --output <FILE> [OPTIONS] [-- <COMMAND>...]
```

`--at` is a 0-based step index. Steps `0..STEP` are replayed; later requests go to live upstreams. Fork accepts the same `--name`, `--match-mode`, `--timing`, `--speed`, `--bind`, upstream, and redaction flags as `record` / `replay`. The saved cassette tags `forked_from` and `fork_step`.

### `flightrec diff`

```text
flightrec diff <BASELINE> <CANDIDATE> [OPTIONS]
```

| Flag | Meaning |
| --- | --- |
| `--format <terminal\|markdown\|json>` | Default `terminal` |
| `--output` / `-o <FILE>` | Also write the rendered report |
| `--max-cost-delta-pct <FLOAT>` | Maximum allowed percentage cost increase |
| `--max-cost-usd <FLOAT>` | Maximum allowed candidate total cost in USD |
| `--max-steps <USIZE>` | Maximum allowed candidate step count |
| `--max-latency-delta-pct <FLOAT>` | Maximum allowed percentage latency increase |
| `--fail-on-tool-drift` | Fail if the tool call sequence diverges |
| `--fail-on-model-change` | Fail if any step changed model |
| `--fail-on-new-errors` | Fail if the candidate introduces new HTTP 4xx/5xx errors |
| `--strict` | Enable the three `--fail-on-*` flags |

Without gates, `diff` reports deltas and exits `0` unless a regression is recorded.

## SDK integration

No application code changes are required. Wrap the process, or export the variables printed in standalone mode.

### Python

```python
import os
from openai import OpenAI

# flightrec record --output session.cassette.json -- python my_agent.py
# injects OPENAI_BASE_URL=http://127.0.0.1:<port>/openai/v1
client = OpenAI()  # reads OPENAI_BASE_URL from the environment
client.chat.completions.create(
    model="gpt-4o",
    messages=[{"role": "user", "content": "hello"}],
)
```

The same pattern applies to Anthropic and Gemini clients that honor `ANTHROPIC_BASE_URL` and `GEMINI_BASE_URL`. MCP clients should read `MCP_SERVER_URL`.

### TypeScript

```typescript
import OpenAI from "openai";

// flightrec record --output session.cassette.json -- node my-agent.js
// injects OPENAI_BASE_URL=http://127.0.0.1:<port>/openai/v1
const client = new OpenAI(); // reads OPENAI_BASE_URL from process.env
await client.chat.completions.create({
  model: "gpt-4o",
  messages: [{ role: "user", content: "hello" }],
});
```

### Rust

```rust
// flightrec record --output session.cassette.json -- cargo run
// injects OPENAI_BASE_URL, ANTHROPIC_BASE_URL, GEMINI_BASE_URL, MCP_SERVER_URL
let base = std::env::var("OPENAI_BASE_URL")
    .unwrap_or_else(|_| "https://api.openai.com/v1".into());
let url = format!("{}/chat/completions", base.trim_end_matches('/'));
```

Any HTTP client can also send traffic to `FLIGHTREC_PROXY_URL` with the `/openai`, `/anthropic`, `/gemini`, or `/mcp` prefix.

## GitHub Actions

This repository ships a composite action at [`action.yml`](action.yml). From the same repository:

```yaml
- uses: ./
  with:
    baseline: cassettes/baseline.cassette.json
    candidate: cassettes/candidate.cassette.json
    format: markdown
    output: flightrec-diff.md
    max-cost-delta-pct: "10"
    max-steps: "20"
    fail-on-tool-drift: "true"
    fail-on-model-change: "true"
    fail-on-new-errors: "true"
```

From another repository, pin a release tag:

```yaml
- uses: suhr25/flightrec@v0.1.0
  with:
    baseline: cassettes/baseline.cassette.json
    candidate: cassettes/candidate.cassette.json
    format: markdown
    output: flightrec-diff.md
    strict: "true"
```

Inputs: `baseline`, `candidate`, `format` (default `markdown`), `output` (default `flightrec-diff.md`), `max-cost-delta-pct`, `max-cost-usd`, `max-steps`, `max-latency-delta-pct`, `fail-on-tool-drift`, `fail-on-model-change`, `fail-on-new-errors`, and `strict`.

Outputs: `report-path` and `passed`. The action runs `flightrec diff` with the configured flags, writes the report, and exits with the `diff` status.

## Workspace layout

| Crate | Path | Role |
| --- | --- | --- |
| `flightrec-core` | `crates/flightrec-core` | Cassette schema, redaction, parsers, matchers, pricing, trajectory diff, formatters |
| `flightrec-proxy` | `crates/flightrec-proxy` | HTTP/SSE record proxy, offline replay server, step-N fork proxy, upstream router |
| `flightrec-cli` | `crates/flightrec-cli` | `flightrec` binary: `inspect`, `record`, `replay`, `fork`, `diff` |

`flightrec-proxy` depends on `flightrec-core`. `flightrec-cli` depends on both.

## Cassette format

Cassettes are pretty-printed JSON with schema version `1`:

```json
{
  "schema_version": 1,
  "metadata": {
    "id": "…",
    "name": "session.cassette",
    "created_at": "2026-12-27T00:00:00Z",
    "command": ["flightrec", "record", "python", "my_agent.py"],
    "flightrec_version": "0.1.0",
    "environment": {},
    "tags": {},
    "summary": {
      "total_interactions": 1,
      "llm_calls": 1,
      "mcp_calls": 0,
      "tool_calls": 0,
      "total_tokens": { "input_tokens": 10, "output_tokens": 4, "cached_input_tokens": 0, "total_tokens": 14 },
      "estimated_cost_usd": 0.000065,
      "total_duration_ms": 42,
      "providers": ["openai"]
    }
  },
  "interactions": [
    {
      "index": 0,
      "id": "…",
      "timestamp": "2026-12-27T00:00:00Z",
      "offset_ms": 0,
      "duration_ms": 42,
      "provider": "openai",
      "request": {
        "method": "POST",
        "url": "https://api.openai.com/v1/chat/completions",
        "path": "/v1/chat/completions",
        "headers": { "authorization": "[REDACTED]" },
        "body": { "type": "json", "value": { "model": "gpt-4o", "messages": [] } }
      },
      "response": {
        "status": 200,
        "headers": { "content-type": "application/json" },
        "body": { "type": "json", "value": { "choices": [] } }
      },
      "semantic": {
        "type": "llm_call",
        "provider": "openai",
        "model": "gpt-4o",
        "messages_count": 1,
        "tool_definitions": [],
        "tool_calls": [],
        "streaming": false
      }
    }
  ]
}
```

Recorded `request.url` and `request.path` are the forwarded upstream URL and path after the proxy strips `/openai`, `/anthropic`, `/gemini`, or `/mcp`. Bodies are stored as `empty`, `json`, `text`, or `base64`. Streaming responses also keep `sse_events` with `offset_ms`, optional `event` / `id`, and `data`. Semantic steps are `llm_call`, `mcp_call`, or `http_call`. Providers are `openai`, `anthropic`, `gemini`, `mcp`, or `unknown`.

Treat cassette files as sensitive even after redaction. Do not commit real recordings. See [SECURITY.md](SECURITY.md).

## Local demo

```bash
bash examples/run_demo.sh
```

The script builds `flightrec` if needed, starts a local Python mock of the OpenAI Chat Completions API, then runs `record`, `inspect`, `replay`, `fork`, and `diff`. It needs no API keys and removes its temporary files on exit.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, crate layout, commit conventions, and the pull request checklist. Report vulnerabilities through [SECURITY.md](SECURITY.md). Release notes live in [CHANGELOG.md](CHANGELOG.md).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.

# flightrec

Record, inspect, and replay LLM and MCP traffic.

## CLI

```bash
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --format json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --step 0
cargo run -p flightrec-cli -- diff baseline.cassette.json candidate.cassette.json
cargo run -p flightrec-cli -- diff baseline.cassette.json candidate.cassette.json --format markdown --output diff.md --strict
cargo run -p flightrec-cli -- record --output session.cassette.json -- python my_agent.py
cargo run -p flightrec-cli -- record --output session.cassette.json
```

`flightrec inspect` accepts `--format <terminal|markdown|json>`, `--step <INDEX>`, `--show-bodies`, and `--max-preview <CHARS>` (default 240).

`flightrec diff <BASELINE> <CANDIDATE>` accepts `--format <terminal|markdown|json>` (default `terminal`) and `--output` / `-o <FILE>` to write the rendered report. CI gates: `--max-cost-delta-pct <FLOAT>`, `--max-cost-usd <FLOAT>`, `--max-steps <USIZE>`, `--max-latency-delta-pct <FLOAT>`, `--fail-on-tool-drift`, `--fail-on-model-change`, `--fail-on-new-errors`, and `--strict` (enables the three fail-on flags).

`flightrec record --output <FILE>` starts a recording proxy and writes a cassette on shutdown. Pass `-- <COMMAND>...` to wrap a child process: the proxy binds `127.0.0.1:0` by default, injects `FLIGHTREC_PROXY_URL`, `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL`, `GEMINI_BASE_URL`, and `MCP_SERVER_URL`, then saves the cassette and exits with the child's status. Without a child command the proxy binds `127.0.0.1:8787`, prints export hints, and records until Ctrl-C. Other flags: `--name <NAME>`, `--bind <ADDR>`, `--openai-upstream <URL>`, `--anthropic-upstream <URL>`, `--gemini-upstream <URL>`, `--mcp-upstream <URL>`, `--default-upstream <URL>`, `--no-redact`, and repeatable `--redact-header <HEADER>`. Secret redaction is on by default.

Global flags: `--color <auto|always|never>` and `--verbose` / `-v`.

Exit codes: `0` success, `1` regression or check failure, `2` usage or runtime error.

# flightrec

Record, inspect, and replay LLM and MCP traffic.

## CLI

```bash
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --format json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --step 0
cargo run -p flightrec-cli -- diff baseline.cassette.json candidate.cassette.json
cargo run -p flightrec-cli -- diff baseline.cassette.json candidate.cassette.json --format markdown --output diff.md --strict
```

`flightrec inspect` accepts `--format <terminal|markdown|json>`, `--step <INDEX>`, `--show-bodies`, and `--max-preview <CHARS>` (default 240).

`flightrec diff <BASELINE> <CANDIDATE>` accepts `--format <terminal|markdown|json>` (default `terminal`) and `--output` / `-o <FILE>` to write the rendered report. CI gates: `--max-cost-delta-pct <FLOAT>`, `--max-cost-usd <FLOAT>`, `--max-steps <USIZE>`, `--max-latency-delta-pct <FLOAT>`, `--fail-on-tool-drift`, `--fail-on-model-change`, `--fail-on-new-errors`, and `--strict` (enables the three fail-on flags).

Global flags: `--color <auto|always|never>` and `--verbose` / `-v`.

Exit codes: `0` success, `1` regression or check failure, `2` usage or runtime error.

# flightrec

Record, inspect, and replay LLM and MCP traffic.

## CLI

```bash
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --format json
cargo run -p flightrec-cli -- inspect path/to/session.cassette.json --step 0
```

`flightrec inspect` accepts `--format <terminal|markdown|json>`, `--step <INDEX>`, `--show-bodies`, and `--max-preview <CHARS>` (default 240). Global flags: `--color <auto|always|never>` and `--verbose` / `-v`.

Exit codes: `0` success, `1` regression or check failure, `2` usage or runtime error.

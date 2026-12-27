# Contributing to flightrec

Thanks for contributing to flightrec. This document covers local setup, crate layout, commit conventions, and the pull request checklist.

By participating, you agree to follow the [Code of Conduct](CODE_OF_CONDUCT.md). Report security issues using the process in [SECURITY.md](SECURITY.md); do not open a public issue for vulnerabilities.

## Local development setup

### Prerequisites

- [Rust](https://rustup.rs/) 1.75 or later (`rust-version` in the workspace `Cargo.toml`)
- `rustfmt` and `clippy` (`rustup component add rustfmt clippy`)
- Git

### Clone and build

```bash
git clone https://github.com/suhr25/flightrec.git
cd flightrec
cargo build --workspace
```

The CLI binary is named `flightrec`:

```bash
cargo run -p flightrec-cli
```

### Checks

Run the same commands CI uses before you open a pull request:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Format the tree in place with `cargo fmt --all`. Clippy treats warnings as errors (`-D warnings`).

## Crate layout

The repository is a Cargo workspace with three crates:

| Crate | Path | Role |
| --- | --- | --- |
| `flightrec-core` | `crates/flightrec-core` | Core types and cassette format for recording and replay |
| `flightrec-proxy` | `crates/flightrec-proxy` | HTTP/SSE and MCP recording and replay proxy |
| `flightrec-cli` | `crates/flightrec-cli` | Command-line interface; binary name `flightrec` |

`flightrec-proxy` depends on `flightrec-core`. `flightrec-cli` depends on both. Shared package metadata and dependency versions live in the root `Cargo.toml`.

Put cassette and recording types in `flightrec-core`, proxy behavior in `flightrec-proxy`, and user-facing commands in `flightrec-cli`.

## Commit conventions

Use [Conventional Commits](https://www.conventionalcommits.org/):

```
<type>: <short summary>
```

Common types:

- `feat`: a user-facing feature
- `fix`: a bug fix
- `docs`: documentation only
- `test`: tests only
- `refactor`: a code change that neither fixes a bug nor adds a feature
- `chore`: tooling, workspace, or maintenance
- `ci`: CI workflow changes

Guidelines:

- Write the summary in the imperative mood (`add cassette redaction`, not `added cassette redaction`)
- Keep the summary concise (about 72 characters or fewer)
- Use the body to explain why the change is needed when that is not obvious
- Keep each commit focused on one logical change

## Pull request checklist

Before you open a pull request against `main`:

- [ ] The change is scoped to one problem or feature
- [ ] `cargo fmt --all -- --check` passes
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` passes
- [ ] `cargo test --workspace` passes
- [ ] New or changed behavior has tests
- [ ] Public APIs, CLI flags, and cassette format changes are documented
- [ ] Fixtures, logs, and example cassettes contain no secrets, tokens, or personal data
- [ ] The pull request description explains the change and how it was tested

Fill in `.github/pull_request_template.md` when you open the pull request.

## Reporting issues

Use the GitHub issue templates for bugs and feature requests. Include reproduction steps, expected behavior, and environment details. Redact credentials and recorded traffic before you paste logs or cassettes.

Security vulnerabilities must follow [SECURITY.md](SECURITY.md).

# Security Policy

flightrec records and replays HTTP, SSE, and MCP traffic through a local proxy. Recorded cassettes can contain credentials, tokens, cookies, and other sensitive data. Please report vulnerabilities privately so they can be fixed before details are public.

## Supported versions

| Version | Supported |
| --- | --- |
| 0.1.x | Yes |
| < 0.1 | No |

Until a stable release, security fixes land on `main` and in the latest 0.1.x release when one exists.

## Reporting a vulnerability

**Do not open a public GitHub issue, pull request, or discussion for a security report.** Public reports can expose users before a fix is available.

Report privately through GitHub:

1. Open [a private vulnerability report](https://github.com/suhr25/flightrec/security/advisories/new) for this repository.
2. If private reporting is unavailable, contact the maintainers through GitHub at https://github.com/suhr25 and ask for a private channel. Do not include exploit details in a public message.

Include as much of the following as you can:

- A description of the issue and its impact
- Affected crate (`flightrec-core`, `flightrec-proxy`, or `flightrec-cli`) and version or commit
- Steps to reproduce, or a minimal proof of concept
- Whether the issue involves redaction bypass, credential leakage, request smuggling, cassette tampering, or replay of sensitive traffic
- Any suggested fix, if you have one

Redact live secrets from reports. Use placeholder values in sample requests, headers, and cassettes.

## What to expect

- We will acknowledge receipt as soon as we can, typically within 3 business days.
- We will investigate the report and keep you updated on status and expected timeline.
- We will work with you on a coordinated disclosure date after a fix is ready.
- We will credit reporters who want to be named, unless they prefer to remain anonymous.

Please give us a reasonable window to ship a fix before any public disclosure. We ask that you avoid accessing data that is not yours, disrupting services, or publishing exploit details before that window ends.

## Scope

In scope:

- Bypass of redaction or secret scrubbing in recorded or replayed traffic
- Leakage of credentials, tokens, cookies, or personal data through cassettes, logs, CLI output, or error messages
- Proxy request or response handling flaws that let an attacker read, modify, or redirect traffic
- Cassette parsing issues that lead to unexpected code execution, path traversal, or denial of service
- Authentication or authorization mistakes in the proxy or CLI that expose recorded sessions

Out of scope:

- Issues that require a local attacker who already has full access to the machine and cassette files
- Reports that consist only of missing security headers on unrelated third-party services
- Social engineering or physical attacks against maintainers or users
- Denial of service that requires the reporter to already control the proxy process

If you are unsure whether a finding is in scope, report it privately anyway.

## Safe handling of recorded traffic

Contributors and users should treat cassettes as sensitive:

- Do not commit real cassettes, `.env` files, or logs that contain secrets
- Redact tokens, cookies, and personal data before sharing fixtures or bug reports
- Prefer synthetic traffic when reproducing issues

See [CONTRIBUTING.md](CONTRIBUTING.md) for development setup and the pull request checklist.

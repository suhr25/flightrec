#!/usr/bin/env bash
# Self-contained flightrec demo. Starts a local mock of the OpenAI Chat
# Completions API, then runs record, inspect, replay, fork, and diff.
# No external API keys are required.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
WORKDIR=""
MOCK_PID=""
FLIGHTREC=""

cleanup() {
  local status=$?
  if [ -n "${MOCK_PID}" ] && kill -0 "${MOCK_PID}" 2>/dev/null; then
    kill "${MOCK_PID}" 2>/dev/null || true
    wait "${MOCK_PID}" 2>/dev/null || true
  fi
  if [ -n "${WORKDIR}" ] && [ -d "${WORKDIR}" ]; then
    rm -rf "${WORKDIR}"
  fi
  exit "${status}"
}
trap cleanup EXIT

need_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    echo "error: required command not found: $1" >&2
    exit 2
  fi
}

need_cmd python3
need_cmd cargo

if [ -x "${ROOT}/target/debug/flightrec" ]; then
  FLIGHTREC="${ROOT}/target/debug/flightrec"
elif [ -x "${ROOT}/target/release/flightrec" ]; then
  FLIGHTREC="${ROOT}/target/release/flightrec"
elif command -v flightrec >/dev/null 2>&1; then
  FLIGHTREC="$(command -v flightrec)"
else
  echo "building flightrec..."
  cargo build -p flightrec-cli --manifest-path "${ROOT}/Cargo.toml"
  FLIGHTREC="${ROOT}/target/debug/flightrec"
fi

WORKDIR="$(mktemp -d "${TMPDIR:-/tmp}/flightrec-demo.XXXXXX")"
PORT_FILE="${WORKDIR}/mock.port"
BASELINE="${WORKDIR}/baseline.cassette.json"
CANDIDATE="${WORKDIR}/candidate.cassette.json"
FORKED="${WORKDIR}/forked.cassette.json"
DIFF_REPORT="${WORKDIR}/diff.md"

cat > "${WORKDIR}/mock_llm.py" << 'PY'
#!/usr/bin/env python3
"""Tiny local mock of the OpenAI Chat Completions API."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import sys


REPLY = os.environ.get("FLIGHTREC_DEMO_REPLY", "hello from mock")


class Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        return

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            payload = json.loads(raw.decode("utf-8") or "{}")
        except json.JSONDecodeError:
            payload = {}

        if self.path.split("?", 1)[0] not in ("/v1/chat/completions", "/chat/completions"):
            body = json.dumps({"error": {"message": "not found", "path": self.path}}).encode()
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return

        model = payload.get("model") or "gpt-4o"
        response = {
            "id": "chatcmpl-demo",
            "object": "chat.completion",
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": REPLY},
                    "finish_reason": "stop",
                }
            ],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 4,
                "total_tokens": 14,
            },
        }
        body = json.dumps(response).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        body = b'{"ok":true}'
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


def main():
    port_file = sys.argv[1]
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    host, port = server.server_address
    with open(port_file, "w", encoding="utf-8") as handle:
        handle.write(str(port))
    print(f"mock llm listening on http://{host}:{port}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
PY

cat > "${WORKDIR}/agent.py" << 'PY'
#!/usr/bin/env python3
"""Minimal agent that calls the OpenAI Chat Completions path via injected env."""

import json
import os
import sys
import urllib.request


def chat(content):
    base = os.environ.get("OPENAI_BASE_URL", "")
    proxy = os.environ.get("FLIGHTREC_PROXY_URL", "")
    if not base.startswith("http://127.0.0.1:") or not base.endswith("/openai/v1"):
        sys.stderr.write("OPENAI_BASE_URL was not injected: %r\n" % base)
        sys.exit(3)
    if not proxy.startswith("http://127.0.0.1:"):
        sys.stderr.write("FLIGHTREC_PROXY_URL was not injected: %r\n" % proxy)
        sys.exit(4)

    request = urllib.request.Request(
        base.rstrip("/") + "/chat/completions",
        data=json.dumps(
            {
                "model": "gpt-4o",
                "messages": [{"role": "user", "content": content}],
            }
        ).encode(),
        headers={
            "Content-Type": "application/json",
            "Authorization": "Bearer demo-placeholder-key",
        },
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        payload = json.loads(response.read().decode())
        replayed = response.headers.get("x-flightrec-replayed")
    text = payload.get("choices", [{}])[0].get("message", {}).get("content")
    return text, replayed


def main():
    mode = sys.argv[1] if len(sys.argv) > 1 else "record"
    expected = os.environ.get("FLIGHTREC_DEMO_EXPECT", "hello from mock")

    if mode == "fork":
        first, replayed = chat("hello")
        if first != expected:
            sys.stderr.write("unexpected replayed payload: %r\n" % first)
            sys.exit(5)
        if replayed != "true":
            sys.stderr.write("step 0 was not replayed from the cassette\n")
            sys.exit(6)
        live_expected = os.environ.get("FLIGHTREC_DEMO_LIVE_EXPECT", "hello from live mock")
        second, live_replayed = chat("live")
        if second != live_expected:
            sys.stderr.write("unexpected live payload: %r\n" % second)
            sys.exit(7)
        if live_replayed == "true":
            sys.stderr.write("step 1 was replayed instead of forwarded live\n")
            sys.exit(8)
        print(first)
        print(second)
        return

    text, replayed = chat("hello")
    if text != expected:
        sys.stderr.write("unexpected payload: %r\n" % text)
        sys.exit(5)
    if mode == "replay" and replayed != "true":
        sys.stderr.write("replay response missing x-flightrec-replayed\n")
        sys.exit(6)
    print(text)


if __name__ == "__main__":
    main()
PY

echo "== starting mock LLM server =="
python3 "${WORKDIR}/mock_llm.py" "${PORT_FILE}" > "${WORKDIR}/mock.log" 2>&1 &
MOCK_PID=$!

for _ in $(seq 1 50); do
  if [ -s "${PORT_FILE}" ]; then
    break
  fi
  if ! kill -0 "${MOCK_PID}" 2>/dev/null; then
    echo "error: mock LLM server exited before becoming ready" >&2
    cat "${WORKDIR}/mock.log" >&2 || true
    exit 2
  fi
  sleep 0.1
done

if [ ! -s "${PORT_FILE}" ]; then
  echo "error: mock LLM server did not publish a port" >&2
  cat "${WORKDIR}/mock.log" >&2 || true
  exit 2
fi

MOCK_PORT="$(cat "${PORT_FILE}")"
MOCK_URL="http://127.0.0.1:${MOCK_PORT}"
echo "mock LLM upstream: ${MOCK_URL}"

echo
echo "== flightrec record =="
FLIGHTREC_DEMO_EXPECT="hello from mock" \
  "${FLIGHTREC}" record \
  --output "${BASELINE}" \
  --name baseline \
  --openai-upstream "${MOCK_URL}" \
  -- python3 "${WORKDIR}/agent.py" record

if grep -q "demo-placeholder-key" "${BASELINE}"; then
  echo "error: cassette still contains the placeholder API key" >&2
  exit 1
fi

echo
echo "== flightrec inspect =="
"${FLIGHTREC}" inspect "${BASELINE}" --color never
"${FLIGHTREC}" inspect "${BASELINE}" --step 0 --show-bodies --color never
"${FLIGHTREC}" inspect "${BASELINE}" --format json --color never >/dev/null

echo
echo "== flightrec replay =="
FLIGHTREC_DEMO_EXPECT="hello from mock" \
  "${FLIGHTREC}" replay "${BASELINE}" --strict -- python3 "${WORKDIR}/agent.py" replay

echo
echo "== restart mock with a live reply for fork =="
kill "${MOCK_PID}" 2>/dev/null || true
wait "${MOCK_PID}" 2>/dev/null || true
MOCK_PID=""
rm -f "${PORT_FILE}"

FLIGHTREC_DEMO_REPLY="hello from live mock" \
  python3 "${WORKDIR}/mock_llm.py" "${PORT_FILE}" > "${WORKDIR}/mock-live.log" 2>&1 &
MOCK_PID=$!

for _ in $(seq 1 50); do
  if [ -s "${PORT_FILE}" ]; then
    break
  fi
  if ! kill -0 "${MOCK_PID}" 2>/dev/null; then
    echo "error: live mock LLM server exited before becoming ready" >&2
    cat "${WORKDIR}/mock-live.log" >&2 || true
    exit 2
  fi
  sleep 0.1
done

MOCK_PORT="$(cat "${PORT_FILE}")"
MOCK_URL="http://127.0.0.1:${MOCK_PORT}"
echo "live mock LLM upstream: ${MOCK_URL}"

echo
echo "== flightrec fork =="
FLIGHTREC_DEMO_EXPECT="hello from mock" \
FLIGHTREC_DEMO_LIVE_EXPECT="hello from live mock" \
  "${FLIGHTREC}" fork "${BASELINE}" \
  --at 1 \
  --output "${FORKED}" \
  --name forked \
  --openai-upstream "${MOCK_URL}" \
  -- python3 "${WORKDIR}/agent.py" fork

echo
echo "== record a matching candidate cassette =="
kill "${MOCK_PID}" 2>/dev/null || true
wait "${MOCK_PID}" 2>/dev/null || true
MOCK_PID=""
rm -f "${PORT_FILE}"

python3 "${WORKDIR}/mock_llm.py" "${PORT_FILE}" > "${WORKDIR}/mock-candidate.log" 2>&1 &
MOCK_PID=$!

for _ in $(seq 1 50); do
  if [ -s "${PORT_FILE}" ]; then
    break
  fi
  if ! kill -0 "${MOCK_PID}" 2>/dev/null; then
    echo "error: candidate mock LLM server exited before becoming ready" >&2
    cat "${WORKDIR}/mock-candidate.log" >&2 || true
    exit 2
  fi
  sleep 0.1
done

MOCK_PORT="$(cat "${PORT_FILE}")"
MOCK_URL="http://127.0.0.1:${MOCK_PORT}"

FLIGHTREC_DEMO_EXPECT="hello from mock" \
  "${FLIGHTREC}" record \
  --output "${CANDIDATE}" \
  --name candidate \
  --openai-upstream "${MOCK_URL}" \
  -- python3 "${WORKDIR}/agent.py" record

echo
echo "== flightrec diff =="
"${FLIGHTREC}" diff "${BASELINE}" "${CANDIDATE}" \
  --format markdown \
  --output "${DIFF_REPORT}" \
  --strict \
  --color never

if [ ! -s "${DIFF_REPORT}" ]; then
  echo "error: diff report was not written" >&2
  exit 1
fi

echo
echo "demo completed successfully"
echo "baseline cassette, forked cassette, and diff report were written under a temporary directory and removed on exit"

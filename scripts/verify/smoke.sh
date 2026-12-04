#!/usr/bin/env bash
# Drive the real binary against the mock provider: no API key, no network.
set -euo pipefail
cd "$(dirname "$0")/../.."

bin=${RPI_BIN:-./target/debug/rpi}
if [[ ! -x "$bin" ]]; then
  echo "rpi binary not found at $bin (run: cargo build)" >&2
  exit 1
fi
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")

# Stay hermetic: drop any RPI_* exported by the invoking shell so the suite
# can never reach a real provider. RPI_BIN was consumed above; per-invocation
# overrides (e.g. `RPI_PROVIDER=anthropic run ...`) are set at call time and
# still win.
for name in $(compgen -e | grep '^RPI_' || true); do
  unset "$name"
done

tmp=$(mktemp -d)
srv=""
cleanup() {
  if [[ -n "$srv" ]]; then
    kill "$srv" 2>/dev/null || true
    wait "$srv" 2>/dev/null || true
  fi
  rm -rf "$tmp"
}
trap cleanup EXIT

mkdir -p "$tmp/work" "$tmp/home"
printf 'hello from the fixture file\n' > "$tmp/work/hello.txt"
log="$tmp/requests.jsonl"

python3 scripts/verify/mock_server.py --port 0 --log "$log" > "$tmp/server.log" 2>&1 &
srv=$!

port=""
for _ in $(seq 1 100); do
  port=$(sed -n 's|.*127\.0\.0\.1:\([0-9][0-9]*\).*|\1|p' "$tmp/server.log" | head -1)
  [[ -n "$port" ]] && break
  sleep 0.1
done
if [[ -z "$port" ]]; then
  echo "mock server did not start:" >&2
  cat "$tmp/server.log" >&2
  exit 1
fi

run() {
  # Caller-provided RPI_* values win; otherwise fall back to the mock defaults.
  ( cd "$tmp/work" && HOME="$tmp/home" \
      RPI_BASE_URL="${RPI_BASE_URL:-http://127.0.0.1:$port/v1}" \
      RPI_API_KEY="${RPI_API_KEY:-test-key}" \
      RPI_MODEL="${RPI_MODEL:-mock-model}" \
      RPI_PROVIDER="${RPI_PROVIDER:-openai}" "$bin" "$@" )
}

check_last_request() {
  # $1 = python expression evaluated with `payload` and `path` in scope
  python3 - "$log" "$1" <<'PY'
import json, sys

path_log, expression = sys.argv[1], sys.argv[2]
lines = [json.loads(line) for line in open(path_log) if line.strip()]
assert lines, "no requests were recorded"
last = lines[-1]
payload = last["payload"]
scope = {"payload": payload, "path": last["path"], "headers": last["headers"]}
result = eval(expression, scope)
print(f"  checked: path={last['path']} model={payload.get('model')!r} -> {result!r}")
if not result:
    raise SystemExit(f"FAIL: assertion did not hold: {expression}")
PY
}

echo "== openai wire format =="
answer=$(run -p "read hello.txt and tell me what it says" 2>"$tmp/stderr.txt")
printf '%s\n' "$answer"
sed -n '1,10p' "$tmp/stderr.txt"
[[ "$(printf '%s\n' "$answer" | head -n 1)" != "" ]] || { echo "FAIL: unexpected leading blank line on stdout" >&2; exit 1; }
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: unexpected answer" >&2; exit 1; }
grep -q "\[tool\] read" "$tmp/stderr.txt" || { echo "FAIL: tool was not invoked" >&2; exit 1; }
echo "ok"

echo "== anthropic wire format =="
answer=$(RPI_PROVIDER=anthropic RPI_MODEL=mock-claude run -p "read hello.txt" 2>"$tmp/stderr2.txt")
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: anthropic answer" >&2; exit 1; }
check_last_request 'path == "/v1/messages" and payload["model"] == "mock-claude"'
latest_session=$(ls -t "$tmp/home/.rpi/sessions"/*/*.jsonl | head -n 1)
grep -q "The fixture file says hello from the mock provider." "$latest_session" || {
  echo "FAIL: anthropic transcript truncated in $latest_session" >&2
  exit 1
}
echo "ok"

echo "== session persistence + resume =="
sessions=$(find "$tmp/home/.rpi/sessions" -name '*.jsonl' | wc -l | tr -d ' ')
[[ "$sessions" -ge 2 ]] || { echo "FAIL: expected session files, got $sessions" >&2; exit 1; }
run --resume -p "continue" >/dev/null 2>"$tmp/stderr3.txt"
grep -q "1 step" "$tmp/stderr3.txt" || { echo "FAIL: resume did not reuse the transcript" >&2; cat "$tmp/stderr3.txt" >&2; exit 1; }
echo "ok"

echo "== .env loading (dotenv) =="
cat > "$tmp/work/.env" <<EOF
# loaded by rpi itself; nothing is exported for this run
RPI_PROVIDER=mimo
RPI_MODEL=dotenv-model
RPI_BASE_URL=http://127.0.0.1:$port/v1
RPI_API_KEY=from-dotenv
EOF
answer=$(
  cd "$tmp/work" && env -u RPI_BASE_URL -u RPI_API_KEY -u RPI_MODEL -u RPI_PROVIDER \
    -u XIAOMI_TOKEN_PLAN_CN_API_KEY -u MIMO_API_KEY -u OPENAI_API_KEY -u ANTHROPIC_API_KEY \
    HOME="$tmp/home" "$bin" -p "read hello.txt" 2>"$tmp/stderr4.txt"
)
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: .env run" >&2; cat "$tmp/stderr4.txt" >&2; exit 1; }
check_last_request 'path == "/v1/chat/completions" and payload["model"] == "dotenv-model" and headers["authorization"] == "Bearer from-dotenv"'
echo "ok"

echo "== real environment wins over .env =="
answer=$(
  cd "$tmp/work" && env -u RPI_BASE_URL -u RPI_API_KEY -u RPI_PROVIDER \
    -u XIAOMI_TOKEN_PLAN_CN_API_KEY -u MIMO_API_KEY -u OPENAI_API_KEY -u ANTHROPIC_API_KEY \
    RPI_MODEL=shell-model HOME="$tmp/home" "$bin" -p "read hello.txt" 2>/dev/null
)
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: precedence run" >&2; exit 1; }
check_last_request 'payload["model"] == "shell-model"'
echo "ok"

echo "== explicit --env-file =="
cat > "$tmp/other.env" <<EOF
RPI_PROVIDER=openai
RPI_MODEL=alt-env-model
RPI_BASE_URL=http://127.0.0.1:$port/v1
RPI_API_KEY=alt-env-key
EOF
answer=$(
  cd "$tmp/work" && env -u RPI_BASE_URL -u RPI_API_KEY -u RPI_MODEL -u RPI_PROVIDER \
    -u XIAOMI_TOKEN_PLAN_CN_API_KEY -u MIMO_API_KEY -u OPENAI_API_KEY -u ANTHROPIC_API_KEY \
    HOME="$tmp/home" "$bin" --env-file "$tmp/other.env" -p "read hello.txt" 2>"$tmp/stderr5.txt"
)
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: --env-file run" >&2; cat "$tmp/stderr5.txt" >&2; exit 1; }
grep -q "loaded env from" "$tmp/stderr5.txt" || { echo "FAIL: --env-file notice missing" >&2; exit 1; }
check_last_request 'payload["model"] == "alt-env-model" and headers["authorization"] == "Bearer alt-env-key"'
echo "ok"

echo "== project conventions loading + --no-conventions =="
cat > "$tmp/work/AGENTS.md" <<'EOF'
Always keep edits minimal and verify with tests.
EOF
run -p "read hello.txt" >/dev/null 2>/dev/null
check_last_request 'any(m.get("role") == "system" and "Always keep edits minimal" in m.get("content", "") for m in payload["messages"])'
run --no-conventions -p "read hello.txt" >/dev/null 2>/dev/null
check_last_request 'all("Always keep edits minimal" not in m.get("content", "") for m in payload["messages"] if m.get("role") == "system")'
echo "ok"

echo "== --read-only drops mutating tools from schema =="
run --read-only -p "read hello.txt" >/dev/null 2>/dev/null
check_last_request '{t["function"]["name"] for t in payload.get("tools", [])}.isdisjoint({"write", "edit", "bash"}) and "read" in {t["function"]["name"] for t in payload.get("tools", [])}'
echo "ok"

echo "== one-shot writes require explicit approval opt-in =="
run -p "write hello.txt" >/dev/null 2>"$tmp/approval.txt"
grep -q "interactive confirmation unavailable" "$tmp/approval.txt"
[[ "$(cat "$tmp/work/hello.txt")" == "hello from the fixture file" ]]
run --yes -p "write hello.txt" >/dev/null 2>"$tmp/approved.txt"
[[ "$(cat "$tmp/work/hello.txt")" == "approved" ]]
echo "ok"

echo "== redirected input keeps the line-based interface =="
answer=$(run </dev/null)
grep -q 'type /help for commands' <<<"$answer"
if run --tui </dev/null >"$tmp/tui-output.txt" 2>"$tmp/tui-error.txt"; then
  echo "FAIL: --tui accepted redirected input" >&2
  exit 1
fi
grep -q -- '--tui requires an interactive terminal' "$tmp/tui-error.txt"
echo "ok"

if [[ "${SKIP_CTRLC_PROBE:-0}" != "1" ]]; then
  echo "== Ctrl+C semantics (pty) =="
  python3 scripts/verify/ctrlc_probe.py --bin "$bin" --delay 3
fi

echo "smoke test passed"

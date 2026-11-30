#!/usr/bin/env bash
# Drive the real binary against the mock provider: no API key, no network.
set -euo pipefail
cd "$(dirname "$0")/.."

bin=${RPI_BIN:-./target/debug/rpi}
if [[ ! -x "$bin" ]]; then
  echo "rpi binary not found at $bin (run: cargo build)" >&2
  exit 1
fi
bin=$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")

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

python3 scripts/mock_server.py --port 0 > "$tmp/server.log" 2>&1 &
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
  ( cd "$tmp/work" && HOME="$tmp/home" \
      RPI_BASE_URL="http://127.0.0.1:$port/v1" \
      RPI_API_KEY=test-key RPI_MODEL=mock-model "$bin" "$@" )
}

echo "== openai wire format =="
answer=$(run -p "read hello.txt and tell me what it says" 2>"$tmp/stderr.txt")
printf '%s\n' "$answer"
sed -n '1,10p' "$tmp/stderr.txt"
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: unexpected answer" >&2; exit 1; }
grep -q "\[tool\] read" "$tmp/stderr.txt" || { echo "FAIL: tool was not invoked" >&2; exit 1; }
echo "ok"

echo "== anthropic wire format =="
answer=$(RPI_PROVIDER=anthropic RPI_MODEL=mock-claude run -p "read hello.txt" 2>"$tmp/stderr2.txt")
grep -q "hello from the mock provider" <<<"$answer" || { echo "FAIL: anthropic answer" >&2; exit 1; }
echo "ok"

echo "== session persistence + resume =="
sessions=$(find "$tmp/home/.rpi/sessions" -name '*.jsonl' | wc -l | tr -d ' ')
[[ "$sessions" -ge 2 ]] || { echo "FAIL: expected session files, got $sessions" >&2; exit 1; }
run --resume -p "continue" >/dev/null 2>"$tmp/stderr3.txt"
grep -q "1 step" "$tmp/stderr3.txt" || { echo "FAIL: resume did not reuse the transcript" >&2; cat "$tmp/stderr3.txt" >&2; exit 1; }
echo "ok"

echo "smoke test passed"

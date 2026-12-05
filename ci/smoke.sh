#!/usr/bin/env bash
# Start a guidenco binary on the synthetic test pattern and drive it over HTTP
# and MCP the way an agent would. Any prefix (e.g. a qemu-user command) can run
# a foreign-architecture binary:
#   ci/smoke.sh target/release/guidenco
#   ci/smoke.sh target/aarch64-unknown-linux-gnu/release/guidenco qemu-aarch64-static -L /usr/aarch64-linux-gnu
set -euo pipefail
BIN=$1; shift
PORT=${PORT:-18080}
TOKEN=smoke-$RANDOM$RANDOM
LOG=$(mktemp)
CAPTURE_TYPE=test HID_ENABLED=off BLE_ENABLED=off TUNNEL_ENABLED=off \
  API_HOST=127.0.0.1 API_PORT=$PORT API_TOKEN=$TOKEN "$@" "$BIN" >"$LOG" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null; cat "$LOG"' EXIT

U=http://127.0.0.1:$PORT
for _ in $(seq 50); do curl -fs "$U/" >/dev/null && break; sleep 0.2; done
A=(-H "Authorization: Bearer $TOKEN")
J=(-H "Content-Type: application/json" -H "Accept: application/json, text/event-stream" -H "MCP-Protocol-Version: 2025-06-18")
fail() { echo "FAIL: $*" >&2; exit 1; }
code() { curl -s -o /dev/null -w '%{http_code}' "$@"; }

[[ $(code "$U/health") == 401 ]] || fail "/health without a token should be 401"
curl -fs "${A[@]}" "$U/health" | grep -q '"status"' || fail "/health"
curl -fs "${A[@]}" -o "$LOG.jpg" "$U/screenshot" || fail "/screenshot"
[[ $(head -c 2 "$LOG.jpg" | od -An -tx1 | tr -d ' ') == ffd8 ]] || fail "/screenshot is not a JPEG"

SID=$(curl -fs -D - -o "$LOG.init" "${A[@]}" "${J[@]}" \
  -d '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}' \
  "$U/mcp" | tr -d '\r' | awk -F': ' 'tolower($1)=="mcp-session-id"{print $2}')
[[ -n $SID ]] || fail "MCP initialize returned no session"
call() { curl -fs "${A[@]}" "${J[@]}" -H "Mcp-Session-Id: $SID" -d "$1" "$U/mcp"; }
call '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' | grep -q '"batch"' || fail "tools/list"
call '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"screenshot","arguments":{}}}' | grep -q '"type":"image"' || fail "screenshot tool"
call '{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_status","arguments":{}}}' | grep -q 'ready' || fail "get_status tool"
echo "smoke test passed"

#!/usr/bin/env bash
# Smoke-test a Xenon engine pack: extract the tarball, start its llama-server
# on a free loopback port with a tiny pinned GGUF, wait for /health, send one
# /v1/chat/completions with a tool + tool_choice "required", assert a
# tool_calls entry comes back, then kill only that PID.
#
#   scripts/smoke-engine.sh <engine tarball>
#
# Env:
#   ENGINE_GGUF     path to a pre-downloaded GGUF (skips the download)
#   ENGINE_CACHE    cache dir for the GGUF (default scripts/stress/out/engine-cache)
#   ENGINE_PORT     fixed port (default: a free one is picked; 8080/18140/20128
#                   are never used)
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }
[[ $# -eq 1 ]] || { echo "usage: $(basename "$0") <engine tarball>" >&2; exit 2; }
TARBALL=$1
[[ -f "$TARBALL" ]] || die "no such tarball: $TARBALL"

HERE=$(cd "$(dirname "$0")" && pwd)
CACHE=${ENGINE_CACHE:-"$HERE/stress/out/engine-cache"}
GGUF_NAME=Qwen3-0.6B-Q4_K_M.gguf
GGUF_URL="https://huggingface.co/lmstudio-community/Qwen3-0.6B-GGUF/resolve/main/$GGUF_NAME"
GGUF_SHA=cd47557a67d7e8f2891d98b5e1dbf2988544569fdf4f1bdb30e92b71aa61b548
GGUF=${ENGINE_GGUF:-"$CACHE/$GGUF_NAME"}

# --- model (cached, verified) ------------------------------------------------
if [[ ! -f "$GGUF" ]]; then
  mkdir -p "$CACHE"
  echo "==> downloading $GGUF_NAME (~460 MB)"
  curl -L --fail --retry 3 -o "$GGUF.part" "$GGUF_URL"
  echo "$GGUF_SHA  $GGUF.part" | shasum -a 256 -c - || { rm -f "$GGUF.part"; die "sha256 mismatch"; }
  mv "$GGUF.part" "$GGUF"
else
  echo "==> using cached $GGUF"
fi
echo "$GGUF_SHA  $GGUF" | shasum -a 256 -c - >/dev/null || die "cached GGUF sha256 mismatch"

# --- extract pack ------------------------------------------------------------
WORK=$(mktemp -d "${TMPDIR:-/tmp}/xenon-smoke.XXXXXX")
PID=
cleanup() {
  if [[ -n "$PID" ]] && kill -0 "$PID" 2>/dev/null; then kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; fi
  rm -rf "$WORK"
}
trap cleanup EXIT

tar -xzf "$TARBALL" -C "$WORK"
SERVER=$(find "$WORK" -type f -name llama-server | head -1)
[[ -n "$SERVER" ]] || die "no llama-server in $TARBALL"
PKG_ROOT=$(cd "$(dirname "$SERVER")/.." && pwd -P)

# --- dependency check (no Homebrew / absolute dylibs) ------------------------
HERE=$(cd "$(dirname "$0")" && pwd)
"$HERE/check-engine-deps.sh" "$PKG_ROOT"

ARCH=$(uname -m)

# --- free port (never 8080 / 18140 / 20128) ----------------------------------
pick_port() {
  local p
  for _ in $(seq 1 50); do
    p=$(( (RANDOM % 40000) + 20000 ))
    case "$p" in 8080 | 18140 | 20128) continue ;; esac
    nc -z 127.0.0.1 "$p" 2>/dev/null || { echo "$p"; return; }
  done
  die "could not find a free port"
}
PORT=${ENGINE_PORT:-$(pick_port)}
case "$PORT" in 8080 | 18140 | 20128) die "refusing reserved port $PORT" ;; esac

# --- start server ------------------------------------------------------------
ARGS=(-m "$GGUF" -c 4096 --host 127.0.0.1 --port "$PORT" --jinja)
if [[ "$ARCH" == x86_64 ]]; then
  ARGS+=(--device none -t "$(sysctl -n hw.physicalcpu)")
fi
echo "==> starting llama-server on 127.0.0.1:$PORT"
"$SERVER" "${ARGS[@]}" >"$WORK/server.log" 2>&1 &
PID=$!

# --- wait for /health --------------------------------------------------------
T0=$(date +%s)
ready=
for _ in $(seq 1 120); do
  if ! kill -0 "$PID" 2>/dev/null; then tail -20 "$WORK/server.log" >&2; die "llama-server exited"; fi
  if curl -sf "http://127.0.0.1:$PORT/health" >/dev/null 2>&1; then ready=1; break; fi
  sleep 0.5
done
T1=$(date +%s)
[[ -n "$ready" ]] || { tail -20 "$WORK/server.log" >&2; die "server not ready after 60s"; }
echo "    ready in $((T1 - T0))s"

# --- tool call ---------------------------------------------------------------
BODY=$(cat <<JSON
{
  "model": "reflex",
  "messages": [{"role": "user", "content": "Open Safari"}],
  "tools": [{
    "type": "function",
    "function": {
      "name": "open_app",
      "description": "Open an application by name",
      "parameters": {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}
    }
  }],
  "tool_choice": "required",
  "temperature": 0,
  "max_tokens": 64,
  "chat_template_kwargs": {"enable_thinking": false}
}
JSON
)
T2=$(date +%s)
RESP=$(curl -sf "http://127.0.0.1:$PORT/v1/chat/completions" -H 'Content-Type: application/json' -d "$BODY") || { tail -20 "$WORK/server.log" >&2; die "chat completion failed"; }
T3=$(date +%s)

TOOL=$(echo "$RESP" | jq -r '.choices[0].message.tool_calls[0].function.name // empty')
[[ "$TOOL" == "open_app" ]] || { echo "$RESP" | jq . >&2; die "expected tool_calls open_app, got '$TOOL'"; }
TOK_S=$(echo "$RESP" | jq -r '.timings.predicted_per_second // empty')

echo "==> smoke OK"
echo "    tool_calls: $TOOL"
echo "    chat round-trip: $((T3 - T2))s"
[ -n "$TOK_S" ] && echo "    tok/s: $TOK_S"
exit 0
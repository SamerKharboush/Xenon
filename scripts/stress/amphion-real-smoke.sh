#!/usr/bin/env bash
# Real-model smoke for the built `amphion-rt` pack (CI only, best effort).
#
# Usage (invoked by .github/workflows/amphion-runtime.yml):
#   scripts/stress/amphion-real-smoke.sh
#
# Env required:
#   ARTIFACT        xenon-amphion-rt-<PACK_REV>-arm64.tar.gz (full path)
#   SUMMARY_MD      where the markdown report is written (also echoed into
#                   $GITHUB_STEP_SUMMARY when set)
#   AMPHIONLIVE_REV pinned upstream commit (informational)
#   EXTRA_4B (optional) "1" runs the guarded pinned 4B delegate probe; set by
#             `workflow_dispatch` input size=4b only.
#
# Best effort: every step is allow-to-fail; the script records failures in the
# report and exits 0 unless the setup itself is broken. The per-step
# `timeout 15m` and `continue-on-error` controls live in the workflow.
#
# Pinned model revisions (never guessed — match pack-manifest.json):
#   amphion 1.7B  AmphionLive/AmphionLive-1.0-1.7B-MLX-4bit @1e7fde…
#   talker        mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-4bit @08c72c…

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
STRESS="$ROOT/src-tauri/target/debug/examples/amphion_stress"

ARTIFACT="${ARTIFACT:-}"
SUMMARY_MD="${SUMMARY_MD:-$ROOT/dist/amphion-smoke.md}"
PACK_REV="${PACK_REV:-local}"
AMPHIONLIVE_REV="${AMPHIONLIVE_REV:-unknown}"
WORK_DIR="${RUNNER_TEMP:-${TMPDIR:-/tmp}}/amphion-real-smoke"

MODEL_REPO="AmphionLive/AmphionLive-1.0-1.7B-MLX-4bit"
MODEL_REV="1e7fdecbdff1a56f3c456e76f87b11258f212919"
TALKER_REPO="mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-4bit"
TALKER_REV="08c72cad5e2fd0f41730c8bd1f28149585e46361"
# Optional guarded 4B probe: only when `workflow_dispatch` selects size=4b.
# Pinned to pack-manifest.json; never guessed at runtime.
EXTRA_4B_REPO="AmphionLive/AmphionLive-1.0-4B-MLX-4bit"
EXTRA_4B_REV="3bba4cb7d70af540fda3fcaeba8b416eff425247"
EXTRA_4B="${EXTRA_4B:-${AMPHION_SMOKE_4B:-0}}"

LOG_MD="$WORK_DIR/body.md"
# Full diagnostic logs (server, client, probes) are uploaded as the
# `amphion-smoke-logs` artifact; the markdown report stays trimmed.
LOGS_DIR="$WORK_DIR/logs"
mkdir -p "$WORK_DIR" "$LOGS_DIR" "$(dirname "$SUMMARY_MD")"
: > "$LOG_MD"
export AMPHION_MODEL_REPO="$MODEL_REPO" AMPHION_MODEL_REV="$MODEL_REV"
export AMPHION_TALKER_REPO="$TALKER_REPO" AMPHION_TALKER_REV="$TALKER_REV"
note() { printf '%s\n' "$1" >> "$LOG_MD"; echo "$1"; }
flush() { cp "$LOG_MD" "$SUMMARY_MD"; }

if [[ ! -f "$STRESS" ]]; then
  cargo build --example amphion_stress --manifest-path "$ROOT/src-tauri/Cargo.toml" \
    || true
fi

if [[ -z "$ARTIFACT" || ! -f "$ARTIFACT" ]]; then
  note "## AmphionLive real-model smoke"
  note ""
  note "SKIPPED: built artifact not found (ARTIFACT unset)."
  flush
  exit 0
fi

note "## AmphionLive real-model smoke"
note ""
note "- pack_rev: \`$PACK_REV\`"
note "- upstream_rev: \`$AMPHIONLIVE_REV\`"
note "- artifact: \`$(basename "$ARTIFACT")\`"
note "- model: \`$MODEL_REPO@${MODEL_REV:0:8}\` · talker: \`$TALKER_REPO@${TALKER_REV:0:8}\`"

PACK_DIR="$WORK_DIR/pack"
rm -rf "$PACK_DIR"
mkdir -p "$PACK_DIR"
if ! tar -xzf "$ARTIFACT" -C "$PACK_DIR"; then
  note ""
  note "FAILED: could not unpack \`$ARTIFACT\`."
  flush
  exit 0
fi
RUNTIME_ROOT="$(find "$PACK_DIR" -maxdepth 2 -type d -name site-packages -print -quit | xargs dirname)"
PYTHON="$RUNTIME_ROOT/python/bin/python3"
# Same environment the app uses when it spawns the server (amphion.rs).
unset PYTHONSTARTUP PYTHONUSERBASE
export PYTHONHOME="$RUNTIME_ROOT/python" PYTHONPATH="$RUNTIME_ROOT/site-packages" PYTHONNOUSERSITE=1 PYTHONDONTWRITEBYTECODE=1
if [[ ! -x "$PYTHON" ]]; then
  note ""
  note "FAILED: pack python missing at \`$RUNTIME_ROOT/python/bin/python3\`."
  flush
  exit 0
fi

cd "$RUNTIME_ROOT" || exit 0

# macOS has no coreutils `timeout`; perl ships with the OS.
run_with_timeout() { local secs="$1"; shift; perl -e 'alarm shift; exec @ARGV or die "exec: $!"' "$secs" "$@"; }

# --- download pinned models with the pack's own python ---------------------
export HF_HOME="${HF_HOME_OVERRIDE:-$WORK_DIR/hf}"
mkdir -p "$HF_HOME"
fetch_models() {
  if [[ "$EXTRA_4B" == "1" ]]; then
    export AMPHION_EXTRA_MODEL_REPO="$EXTRA_4B_REPO"
    export AMPHION_EXTRA_MODEL_REV="$EXTRA_4B_REV"
  else
    unset AMPHION_EXTRA_MODEL_REPO AMPHION_EXTRA_MODEL_REV
  fi
  HF_HOME="$HF_HOME" "$PYTHON" - <<'PY' || return 1
import os
import sys
from huggingface_hub import snapshot_download
pinned = [
    (os.environ["AMPHION_MODEL_REPO"], os.environ["AMPHION_MODEL_REV"]),
    (os.environ["AMPHION_TALKER_REPO"], os.environ["AMPHION_TALKER_REV"]),
]
if os.environ.get("AMPHION_EXTRA_MODEL_REPO"):
    pinned.append(
        (os.environ["AMPHION_EXTRA_MODEL_REPO"], os.environ["AMPHION_EXTRA_MODEL_REV"])
    )
for repo, revision in pinned:
    try:
        path = snapshot_download(repo_id=repo, revision=revision)
        print(f"ok {repo} -> {path}")
    except Exception as exc:  # noqa: BLE001
        print(f"error {repo}: {exc}", file=sys.stderr)
        sys.exit(1)
PY
}

if ! fetch_models; then
  note ""
  note "FAILED: could not download the pinned models (network/registry)."
  flush
  exit 0
fi

MODEL_DIR="$(HF_HOME="$HF_HOME" "$PYTHON" -c 'import sys;from huggingface_hub import snapshot_download;print(snapshot_download(repo_id="AmphionLive/AmphionLive-1.0-1.7B-MLX-4bit",revision="1e7fdecbdff1a56f3c456e76f87b11258f212919",local_files_only=True))')"
TALKER_DIR="$(HF_HOME="$HF_HOME" "$PYTHON" -c 'import sys;from huggingface_hub import snapshot_download;print(snapshot_download(repo_id="mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-4bit",revision="08c72cad5e2fd0f41730c8bd1f28149585e46361",local_files_only=True))')"
note "- model_dir: \`$MODEL_DIR\` · talker_dir: \`$TALKER_DIR\`"

# --- test wav ---------------------------------------------------------------
WAV="$WORK_DIR/in.wav"
if command -v say >/dev/null 2>&1 && command -v afconvert >/dev/null 2>&1; then
  WAV_SOURCE="say + afconvert (16 kHz mono LEI16)"
  say -o "$WORK_DIR/x.aiff" "what time is it" && \
    afconvert -f WAVE -d LEI16@16000 -c 1 "$WORK_DIR/x.aiff" "$WAV" || WAV_SOURCE="numpy sine fallback"
fi
if [[ ! -f "$WAV" ]]; then
  WAV_SOURCE="numpy sine fallback"
  HF_HOME="$HF_HOME" "$PYTHON" - "$WAV" <<'PY' || exit 0
import sys
import numpy as np
import wave
path = sys.argv[1]
duration_s, rate = 3.0, 16_000
t = np.linspace(0, int(duration_s * rate), int(duration_s * rate), endpoint=False)
sig = 0.2 * np.sin(2 * np.pi * 180.0 * t) + 0.05 * np.random.default_rng(1).standard_normal(t.size)
sig = (np.clip(sig, -1.0, 1.0) * 32767).astype("<i2")
with wave.open(path, "wb") as out:
    out.setnchannels(1)
    out.setsampwidth(2)
    out.setframerate(rate)
    out.writeframes(sig.tobytes())
PY
fi
note "- input wav: \`$WAV_SOURCE\` → \`$WAV\`"

# --- run_wav.py (offline, 15 min cap) ---------------------------------------
RUNWAV="$RUNTIME_ROOT/mac/run_wav.py"
if [[ ! -f "$RUNWAV" ]]; then
  RUNWAV="$ROOT/mac/run_wav.py"
fi
RUNWAV_JSON="$WORK_DIR/runwav.json"

note ""
note "### mac/run_wav.py (15 min cap)"
note ""
note '```'
if command -v /usr/bin/time >/dev/null 2>&1; then
  run_with_timeout 900 /usr/bin/time -l env \
    PYTHONHOME="$RUNTIME_ROOT/python" \
    PYTHONPATH="$RUNTIME_ROOT/site-packages" \
    PYTHONNOUSERSITE=1 \
    HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
    "$PYTHON" "$RUNWAV" \
      --model-dir "$MODEL_DIR" \
      --input "$WAV" \
      --talker-backend mlx-audio \
      --mlx-audio-model "$TALKER_DIR" \
      --json-out "$RUNWAV_JSON" 2> "$WORK_DIR/runwav-time.txt" | tee "$WORK_DIR/runwav.out"
  RUNWAV_STATUS=${PIPESTATUS[0]}
  PEAK_RSS="$(awk '/maximum resident set size/ {print $1}' "$WORK_DIR/runwav-time.txt" | tail -1)"
else
  run_with_timeout 900 env \
    PYTHONHOME="$RUNTIME_ROOT/python" \
    PYTHONPATH="$RUNTIME_ROOT/site-packages" \
    PYTHONNOUSERSITE=1 \
    HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
    "$PYTHON" "$RUNWAV" \
      --model-dir "$MODEL_DIR" \
      --input "$WAV" \
      --talker-backend mlx-audio \
      --mlx-audio-model "$TALKER_DIR" \
      --json-out "$RUNWAV_JSON" | tee "$WORK_DIR/runwav.out"
  RUNWAV_STATUS=${PIPESTATUS[0]}
  PEAK_RSS=""
fi
# Text the model did (or did not) speak, from the offline report.
REPLY_TEXT="$("$PYTHON" -c 'import json,sys;d=json.load(open(sys.argv[1]));r=d.get("replies") or [];print((r[-1].get("text") if r else "") or "NONE")' "$RUNWAV_JSON" 2>/dev/null | tail -1)"
note "- reply text: \`${REPLY_TEXT:-unavailable}\`"

# --- run_wav.py in `delegation` mode: does it emit a tool_call? ------------
# Utterance chosen to invite a `delegate` call ("open safari and search for
# the weather"). Upstream `run_wav_file` does not surface tool_calls in its
# JSON events (engine.py records only reply.started/yield/reply.done), so
# detection greps stdout + JSON for `tool_call`; a negative may be a false
# negative, hence the raw tail recorded below for manual inspection.
DELEG_WAV="$WORK_DIR/delegation.wav"
DELEG_WAV_SOURCE="reused input wav (say/afconvert unavailable)"
if command -v say >/dev/null 2>&1 && command -v afconvert >/dev/null 2>&1; then
  DELEG_WAV_SOURCE="say + afconvert (16 kHz mono LEI16)"
  say -o "$WORK_DIR/delegation.aiff" "open safari and search for the weather" && \
    afconvert -f WAVE -d LEI16@16000 -c 1 "$WORK_DIR/delegation.aiff" "$DELEG_WAV" || \
    DELEG_WAV_SOURCE="reused input wav (say/afconvert failed)"
fi
[[ -f "$DELEG_WAV" ]] || DELEG_WAV="$WAV"
MODE_OUT="$WORK_DIR/runwav-delegation.out"
note "- delegation input wav: \`$DELEG_WAV_SOURCE\` → \`$DELEG_WAV\`"
MODE_STATUS=None
TOOL_CALL_SEEN=None
if command -v /usr/bin/time >/dev/null 2>&1; then
  run_with_timeout 900 /usr/bin/time -l env \
    PYTHONHOME="$RUNTIME_ROOT/python" \
    PYTHONPATH="$RUNTIME_ROOT/site-packages" \
    PYTHONNOUSERSITE=1 \
    HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
    "$PYTHON" "$RUNWAV" \
      --model-dir "$MODEL_DIR" \
      --input "$DELEG_WAV" \
      --mode delegation \
      --talker-backend mlx-audio \
      --mlx-audio-model "$TALKER_DIR" \
      --json-out "$WORK_DIR/runwav-delegation.json" 2> "$WORK_DIR/runwav-mode-time.txt" | tee "$MODE_OUT"
  MODE_STATUS=${PIPESTATUS[0]}
else
  run_with_timeout 900 env \
    PYTHONHOME="$RUNTIME_ROOT/python" \
    PYTHONPATH="$RUNTIME_ROOT/site-packages" \
    PYTHONNOUSERSITE=1 \
    HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
    "$PYTHON" "$RUNWAV" \
      --model-dir "$MODEL_DIR" \
      --input "$DELEG_WAV" \
      --mode delegation \
      --talker-backend mlx-audio \
      --mlx-audio-model "$TALKER_DIR" \
      --json-out "$WORK_DIR/runwav-delegation.json" | tee "$MODE_OUT"
  MODE_STATUS=${PIPESTATUS[0]}
fi
if grep -q "tool_call" "$MODE_OUT" "$WORK_DIR/runwav-delegation.json" 2>/dev/null; then
  TOOL_CALL_SEEN="yes"
else
  TOOL_CALL_SEEN="no (grep of stdout+JSON; upstream JSON omits tool_calls, may be a false negative)"
fi
note "- run_wav --mode delegation exit: $MODE_STATUS · tool_call emitted: $TOOL_CALL_SEEN"
tail -c 3000 "$MODE_OUT" 2>/dev/null | sed 's/\(.\{160\}\).*/\1…/' \
  | while IFS= read -r line; do printf '  %s\n' "$line" >> "$LOG_MD"; done || true
note "run_wav exit: $RUNWAV_STATUS"
note '```'
tail -c 3000 "$WORK_DIR/runwav.out" 2>/dev/null | sed 's/\(.\{160\}\).*/\1…/' \
  | while IFS= read -r line; do printf '  %s\n' "$line" >> "$LOG_MD"; done || true
# The tail above appends directly; mirror it into $LOG_MD only.
PEAK_RSS_BYTES="$PEAK_RSS"
PEAK_RSS_KB=""
if [[ -n "$PEAK_RSS_BYTES" ]]; then
  PEAK_RSS_KB="$((PEAK_RSS_BYTES / 1024))"
fi
[[ -n "$PEAK_RSS_KB" ]] || PEAK_RSS_KB="n/a"
note ""
note "- peak RSS: ${PEAK_RSS_KB} KB ($PEAK_RSS_BYTES bytes from /usr/bin/time -l)"

# --- server + real client ---------------------------------------------------
SERVER_LOG="$LOGS_DIR/server.log"
PORT="$("$PYTHON" -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')"
note ""
note "### python -m amphionlive_mlx.server + real client"
note ""
SERVER_PID=""
cleanup() {
  [[ -n "$SERVER_PID" ]] && kill "$SERVER_PID" 2>/dev/null
  return 0
}
trap cleanup EXIT

env \
  PYTHONHOME="$RUNTIME_ROOT/python" \
  PYTHONPATH="$RUNTIME_ROOT/site-packages" \
  PYTHONNOUSERSITE=1 \
  PYTHONDONTWRITEBYTECODE=1 \
  PYTHONUNBUFFERED=1 \
  PATH="$RUNTIME_ROOT/python/bin:/usr/bin:/bin" \
  HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
  HF_HUB_DISABLE_TELEMETRY=1 \
  XDG_CACHE_HOME="$WORK_DIR/cache" \
  "$PYTHON" -m amphionlive_mlx.server \
    --model-dir "$MODEL_DIR" \
    --host 127.0.0.1 --port "$PORT" \
    --talker-backend mlx-audio \
    --mlx-audio-model "$TALKER_DIR" \
    --voice serena > "$SERVER_LOG" 2>&1 &
SERVER_PID=$!

HEALTH_OK=""
for _ in $(seq 1 240); do
  if curl -fsS --max-time 2 "http://127.0.0.1:$PORT/healthz" >/dev/null 2>&1; then
    HEALTH_OK=1
    break
  fi
  if [[ -n "$SERVER_PID" ]] && ! kill -0 "$SERVER_PID" 2>/dev/null; then
    break
  fi
  sleep 1
done

if [[ -n "$HEALTH_OK" ]]; then
  note "- \`/healthz\`: ready on 127.0.0.1:$PORT"
  note ""
  note '```'
  run_with_timeout 1500 env \
    AMPHION_REAL_SERVER_URL="ws://127.0.0.1:$PORT/ws/amphionlive" \
    AMPHION_REAL_SERVER_WAV="$WAV" \
    "$STRESS" --real-server "ws://127.0.0.1:$PORT/ws/amphionlive" --trace \
      > "$LOGS_DIR/client.out" 2>&1
  CLIENT_STATUS=$?
  note "client exit: $CLIENT_STATUS"
  sed 's/\(.\{200\}\).*/\1…/' "$LOGS_DIR/client.out" | while IFS= read -r line; do
    printf '  %s\n' "$line" >> "$LOG_MD"
  done
  note '```'

  # Delegate probe on the same 1.7B server: three instruction variants,
  # bounded by `run_with_timeout`; no extra server start per variant.
  note ""
  note "### delegate probe (1.7B, 3 instruction variants)"
  note ""
  for VARIANT in xenon none legacy; do
    note "#### instructions-variant $VARIANT"
    note '```'
    run_with_timeout 1800 env \
      AMPHION_REAL_SERVER_URL="ws://127.0.0.1:$PORT/ws/amphionlive" \
      "$STRESS" --real-server "ws://127.0.0.1:$PORT/ws/amphionlive" \
        --delegate-probe --instructions-variant "$VARIANT" \
        > "$LOGS_DIR/probe-$VARIANT.out" 2>&1
    PROBE_STATUS=$?
    note "probe variant=$VARIANT exit: $PROBE_STATUS"
    sed 's/\(.\{200\}\).*/\1…/' "$LOGS_DIR/probe-$VARIANT.out" | while IFS= read -r line; do
      printf '  %s\n' "$line" >> "$LOG_MD"
    done
    note '```'
  done
else
  note "- FAILED: server never became ready on 127.0.0.1:$PORT"
fi

# Server log tail goes into the summary either way (last 80 lines).
note ""
note "### server log (last 80 lines)"
note ""
note '```'
tail -n 80 "$SERVER_LOG" 2>/dev/null | sed 's/\(.\{200\}\).*/\1…/' | while IFS= read -r line; do
  printf '  %s\n' "$line" >> "$LOG_MD"
done
note '```'

kill "$SERVER_PID" 2>/dev/null || true
trap - EXIT

# --- optional guarded 4B delegate probe (manual dispatch only) -------------
# Same wire path as the 1.7B probe, on a pinned 4B model; only reachable when
# `workflow_dispatch` asks for size=4b (never on branch/tag CI).
if [[ "$EXTRA_4B" == "1" ]]; then
  export AMPHION_EXTRA_MODEL_REPO="$EXTRA_4B_REPO"
  export AMPHION_EXTRA_MODEL_REV="$EXTRA_4B_REV"
  EXTRA_4B_DIR="$(HF_HOME="$HF_HOME" "$PYTHON" -c 'import os;from huggingface_hub import snapshot_download;print(snapshot_download(repo_id=os.environ["AMPHION_EXTRA_MODEL_REPO"],revision=os.environ["AMPHION_EXTRA_MODEL_REV"],local_files_only=True))' 2>/dev/null | tail -1)"
  note ""
  note "### optional guarded 4B delegate probe"
  note ""
  if [[ -z "$EXTRA_4B_DIR" || ! -d "$EXTRA_4B_DIR" ]]; then
    note "SKIPPED: pinned 4B model not cached (\`$EXTRA_4B_REPO@${EXTRA_4B_REV:0:8}\`)."
  else
    note "- model_dir: \`$EXTRA_4B_DIR\`"
    EXTRA_PORT="$("$PYTHON" -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1]);s.close()')"
    EXTRA_LOG="$LOGS_DIR/server-4b.log"
    env \
      PYTHONHOME="$RUNTIME_ROOT/python" \
      PYTHONPATH="$RUNTIME_ROOT/site-packages" \
      PYTHONNOUSERSITE=1 \
      PYTHONDONTWRITEBYTECODE=1 \
      PYTHONUNBUFFERED=1 \
      PATH="$RUNTIME_ROOT/python/bin:/usr/bin:/bin" \
      HF_HOME="$HF_HOME" HF_HUB_OFFLINE=1 TRANSFORMERS_OFFLINE=1 HF_DATASETS_OFFLINE=1 \
      HF_HUB_DISABLE_TELEMETRY=1 \
      XDG_CACHE_HOME="$WORK_DIR/cache" \
      "$PYTHON" -m amphionlive_mlx.server \
        --model-dir "$EXTRA_4B_DIR" \
        --host 127.0.0.1 --port "$EXTRA_PORT" \
        --talker-backend mlx-audio \
        --mlx-audio-model "$TALKER_DIR" \
        --voice serena > "$EXTRA_LOG" 2>&1 &
    EXTRA_PID=$!
    EXTRA_HEALTH_OK=""
    for _ in $(seq 1 240); do
      if curl -fsS --max-time 2 "http://127.0.0.1:$EXTRA_PORT/healthz" >/dev/null 2>&1; then
        EXTRA_HEALTH_OK=1
        break
      fi
      if [[ -n "$EXTRA_PID" ]] && ! kill -0 "$EXTRA_PID" 2>/dev/null; then
        break
      fi
      sleep 1
    done
    if [[ -n "$EXTRA_HEALTH_OK" ]]; then
      note "- \`/healthz\`: ready on 127.0.0.1:$EXTRA_PORT"
      note '```'
      run_with_timeout 900 env \
        AMPHION_REAL_SERVER_URL="ws://127.0.0.1:$EXTRA_PORT/ws/amphionlive" \
        "$STRESS" --real-server "ws://127.0.0.1:$EXTRA_PORT/ws/amphionlive" \
          --delegate-probe --instructions-variant xenon \
          > "$LOGS_DIR/probe-4b.out" 2>&1
      EXTRA_PROBE_STATUS=$?
      note "probe 4B xenon exit: $EXTRA_PROBE_STATUS"
      sed 's/\(.\{200\}\).*/\1…/' "$LOGS_DIR/probe-4b.out" | while IFS= read -r line; do
        printf '  %s\n' "$line" >> "$LOG_MD"
      done
      note '```'
    else
      note "FAILED: 4B server never became ready on 127.0.0.1:$EXTRA_PORT"
    fi
    kill "$EXTRA_PID" 2>/dev/null || true
    tail -n 40 "$EXTRA_LOG" 2>/dev/null | sed 's/\(.\{160\}\).*/\1…/' \
      | while IFS= read -r line; do printf '  %s\n' "$line" >> "$LOG_MD"; done || true
  fi
fi

# --- mx.default_device ------------------------------------------------------
note ""
note "### mx.default_device"
MX_DEVICE="$(env PYTHONHOME="$RUNTIME_ROOT/python" PYTHONPATH="$RUNTIME_ROOT/site-packages" \
  PYTHONNOUSERSITE=1 HF_HOME="$HF_HOME" \
  "$PYTHON" -c 'import mlx.core as mx; print(mx.default_device())' 2>/dev/null | tail -1)"
if [[ -z "$MX_DEVICE" ]]; then
  # No Metal / no mlx on this runner: recorded, never gating.
  MX_DEVICE="unavailable"
fi
note "- mx.default_device: \`$MX_DEVICE\`"

# --- final report -----------------------------------------------------------
flush

# Full logs (server stdout, client output, probe rows) for the
# `amphion-smoke-logs` artifact — see .github/workflows/amphion-runtime.yml.
for extra_log in "$WORK_DIR"/runwav.out "$WORK_DIR"/runwav-delegation.out \
  "$WORK_DIR"/runwav.json "$WORK_DIR"/runwav-delegation.json; do
  [[ -f "$extra_log" ]] && cp "$extra_log" "$LOGS_DIR"/
done
echo "smoke logs: $LOGS_DIR"

if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  cat "$SUMMARY_MD" >> "$GITHUB_STEP_SUMMARY"
fi

echo "smoke report: $SUMMARY_MD"
exit 0
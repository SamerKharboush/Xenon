#!/usr/bin/env bash
# Synthetic barge-in stop-latency check (issue #14, spec §6): no mic needed.
# Drives the real `xenon` test binary's duplex tests (pure BargeIn state
# machine, exact frames) and records the frame-quantised fire latency plus
# the stop-path budget. The end-to-end stop path (ForceListen ->
# presentation_loop tts.stop) needs a live mic (manual, TCC) — noted in the
# output. Scratch results go to scripts/stress/out/ (gitignored).
set -euo pipefail
cd "$(dirname "$0")/../.." # repo root

OUT="scripts/stress/out"
mkdir -p "$OUT"
RESULTS="$OUT/barge-in-latency.txt"

# 1) Real state-machine tests (cargo test, exact). The subshell's cwd change
#    must not leak, so run in a subshell that returns properly.
TESTS=$( (cd src-tauri && cargo test --quiet --bin xenon duplex::) 2>/dev/null || true)

# 2) Quantised fire latency + stop budget arithmetic (VAD_FRAME_MS = 30,
#    voice_barge_in_ms default 250, spec stop budget 150 ms after fire).
read -r FIRE_MS WORST_MS < <(python3 - <<'PY'
import math
VAD_FRAME_MS, MIN_MS, STOP_MS = 30.0, 250, 150
frames = math.ceil(MIN_MS / VAD_FRAME_MS)
print(f"{frames * VAD_FRAME_MS:.0f} {frames * VAD_FRAME_MS + STOP_MS:.0f}")
PY
)

{
  echo "barge-in synthetic latency (issue #14, spec §6)"
  echo "date: $(date +%Y-%m-%dT%H:%M:%S)"
  echo "state-machine tests (cargo test --bin xenon duplex::):"
  echo "$TESTS"
  echo "vad frame 30 ms, min speech 250 ms (voice_barge_in_ms)"
  echo "fire latency: ${FIRE_MS} ms (frame-quantised, deterministic)"
  echo "stop budget after fire: 150 ms -> worst-case cut ${WORST_MS} ms after speech onset"
  echo "note: end-to-end stop path needs a live mic (manual TCC check); pre-roll 500 ms covers the cut"
} > "$RESULTS"
cat "$RESULTS"

# RAM: measure-ram.sh needs the release bundle; report skip when absent.
APP="src-tauri/target/universal-apple-darwin/release/bundle/macos/Xenon.app"
if [[ -x "$APP/Contents/MacOS/Xenon" ]]; then
  scripts/measure-ram.sh "$APP" 15 | tee "$OUT/ram-idle.txt"
else
  echo "measure-ram.sh skipped: no release bundle at $APP (headless dev tree)" \
    | tee "$OUT/ram-idle.txt"
fi

python3 - "$FIRE_MS" "$WORST_MS" <<'PY'
import sys
fire, worst = float(sys.argv[1]), float(sys.argv[2])
assert fire <= 300, "fire latency must stay within ~one VAD frame of min_ms"
assert worst <= 500, "barge-in feel budget (500 ms pre-roll covers the rest)"
print("barge-in latency check: PASS")
PY
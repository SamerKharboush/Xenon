#!/usr/bin/env bash
# AmphionLive `duplex_v5_1` protocol/result/memory stress harness.
#
# Usage:
#   scripts/stress/amphion-stress.sh [--quick] [--soak-secs N]
#   scripts/stress/amphion-stress.sh [--scenario NAME] [--iterations N] [--soak-secs N]
#   scripts/stress/amphion-stress.sh --list
#
# Scenarios: streaming, tool, memory, interrupt, cancel, invalid, no_provider,
# long, unicode, multi, session_start, session_start_supervised,
# session_start_unsupervised, first_audio, first_audio_total,
# first_audio_mock_model, first_audio_overhead, barge_in, delegate,
# kill_restart, restart, three_crashes, concurrency, soak, stress,
# lag_fallback, real_server, delegate_probe.
#
# Builds `amphion_stress` + `amphion_mock_server` and exports
# `XENON_AMPHION_TEST_SERVER_BIN` (unless already set) so measured scenarios
# run against the mock server. `AMPHION_MOCK_MODEL_MS` may be set externally
# to simulate mock model latency for first-audio overhead.
#
# No model pack, Python runtime, Apple Silicon, or network is required.
# Real-model verification is separate (`amphion_live_real_pack_smoke`
# on Apple Silicon + installed amphion-rt / amphion-* / talker packs).

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC="$ROOT/src-tauri"

cd "$SRC"
cargo build --example amphion_stress --example amphion_mock_server
export XENON_AMPHION_TEST_SERVER_BIN="${XENON_AMPHION_TEST_SERVER_BIN:-$SRC/target/debug/examples/amphion_mock_server}"
export AMPHION_MOCK_MODEL_MS="${AMPHION_MOCK_MODEL_MS:-25}"
exec "$SRC/target/debug/examples/amphion_stress" "$@"

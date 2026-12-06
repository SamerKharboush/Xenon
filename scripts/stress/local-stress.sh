#!/usr/bin/env bash
# Fully-local end-to-end stress harness (Mac Pro, x86-avx, engine b12977).
#
# Runs src-tauri/examples/local_stress.rs: real whisper STT + Silero VAD +
# whisper wake + T0 intent + T1 reflex over a managed llama-server sidecar +
# Kokoro TTS, 30 `say` utterances, concurrency, engine supervision, and a
# timed soak with RSS/CPU sampling. Tools are stubbed (never executed).
#
# The example is launched with HOME pointed at a scratch dir so engine.rs
# (engines/ + models/reflex + logs) never touches the user's real config.
# Voice models are READ from the user's app-support dir; the engine pack and
# LFM3 GGUF are downloaded (sha256 verified) into scripts/stress/out/.
#
# Usage:
#   scripts/stress/local-stress.sh [--quick] [--minutes N]
# Env:
#   XENON_ENGINE_PACK   engine pack tar.gz (default: out/engine/*x86_64.tar.gz)
#   XENON_REFLEX_GGUF   LFM3 GGUF (default: out/models/LFM3-1.7B-Q4_K_M.gguf)
#   XENON_SKIP_DOWNLOAD=1  reuse existing files, skip download/verify

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC="$ROOT/src-tauri"
OUT="$ROOT/scripts/stress/out"
MODELS="$OUT/models"
LOCAL_OUT="$OUT/local"
MANIFEST="$SRC/assets/pack-manifest.json"
REAL_HOME="$HOME"
APP_MODELS="$REAL_HOME/Library/Application Support/com.xenon.app/models"

mkdir -p "$MODELS" "$LOCAL_OUT" "$OUT/engine"

# --- engine pack ---
if [[ -z "${XENON_ENGINE_PACK:-}" ]]; then
  XENON_ENGINE_PACK="$(ls -1 "$OUT"/engine/xenon-engine-*-x86_64.tar.gz 2>/dev/null | head -1 || true)"
fi
if [[ -z "$XENON_ENGINE_PACK" || ! -f "$XENON_ENGINE_PACK" ]]; then
  echo "error: engine pack not found (set XENON_ENGINE_PACK)" >&2
  exit 1
fi
export XENON_ENGINE_PACK

# --- manifest field lookup (pretty JSON, one field per line) ---
manifest_field() { # id field
  awk -v id="$1" -v want="$2" '
    { if ($0 ~ /"id"[[:space:]]*:/) { n = split($0, a, "\""); cur = a[4] }
      if (cur == id && $0 ~ ("\"" want "\":")) { n = split($0, a, "\""); print a[4]; exit } }
  ' "$MANIFEST"
}

download_verified() { # id
  local id="$1" url sha file dest got
  url="$(manifest_field "$id" url)"
  sha="$(manifest_field "$id" sha256)"
  file="$(manifest_field "$id" file)"
  if [[ -z "$url" || -z "$sha" || -z "$file" ]]; then
    echo "error: component '$id' not in manifest" >&2
    return 1
  fi
  dest="$MODELS/$file"
  if [[ -f "$dest" ]]; then
    got="$(shasum -a 256 "$dest" | awk '{print $1}')"
    if [[ "$got" == "$sha" ]]; then
      echo "ok ($id): $dest (sha256 verified)"
      return 0
    fi
    echo "sha mismatch ($id); re-downloading" >&2
  fi
  if [[ "${XENON_SKIP_DOWNLOAD:-0}" == "1" ]]; then
    echo "skip download ($id): missing $dest" >&2
    return 1
  fi
  echo "downloading $id -> $dest"
  curl -fL --retry 5 -C - -o "$dest.part" "$url"
  got="$(shasum -a 256 "$dest.part" | awk '{print $1}')"
  if [[ "$got" != "$sha" ]]; then
    rm -f "$dest.part"
    echo "error: sha256 mismatch for $id (expected $sha, got $got)" >&2
    return 1
  fi
  mv "$dest.part" "$dest"
  echo "ok ($id): $dest (sha256 verified)"
}

# --- LFM3 reflex model (required) ---
if [[ -z "${XENON_REFLEX_GGUF:-}" ]]; then
  XENON_REFLEX_GGUF="$MODELS/LFM3-1.7B-Q4_K_M.gguf"
fi
if [[ ! -f "$XENON_REFLEX_GGUF" ]]; then
  download_verified reflex-lfm3-1.7b
fi
export XENON_REFLEX_GGUF

# --- voice models must exist (read-only) ---
for f in ggml-base.en.bin ggml-silero-v6.2.0.bin ggml-tiny.en.bin; do
  if [[ ! -f "$APP_MODELS/$f" ]]; then
    echo "error: voice model missing at $APP_MODELS/$f" >&2
    exit 1
  fi
done
if [[ ! -f "$APP_MODELS/kokoro-multi-lang-v1_0/model.onnx" ]]; then
  echo "error: Kokoro model missing at $APP_MODELS/kokoro-multi-lang-v1_0" >&2
  exit 1
fi

# --- build ---
cd "$SRC"
echo "building local_stress example..."
cargo build --example local_stress

# --- run with a scratch HOME so engine.rs never touches the real config ---
SCRATCH="$LOCAL_OUT/home"
rm -rf "$SCRATCH"
mkdir -p "$SCRATCH"
# Pre-extract the engine pack into the scratch engines dir so install() skips
# the download, and stage the OpenSSL 3 dylibs the pack links against but does
# not bundle (dyld hard-codes /usr/local/opt/openssl@3/lib). The system has no
# Homebrew; reuse the Python framework's copies. Harness-only; the pack itself
# is missing them (reported in docs/stress-report.md).
ENGINE_TAG="$(basename "$XENON_ENGINE_PACK" .tar.gz | sed 's/^xenon-engine-//; s/-x86_64$//')"
ENGINE_DIR="$SCRATCH/Library/Application Support/com.xenon.app/engines/$ENGINE_TAG"
mkdir -p "$ENGINE_DIR"
tar -xzf "$XENON_ENGINE_PACK" -C "$ENGINE_DIR"
PYSSL="/Library/Frameworks/Python.framework/Versions/3.14/lib"
if [[ -d "$ENGINE_DIR/xenon-engine-$ENGINE_TAG-x86_64/lib" ]]; then
  LIBDIR="$ENGINE_DIR/xenon-engine-$ENGINE_TAG-x86_64/lib"
elif [[ -d "$ENGINE_DIR/lib" ]]; then
  LIBDIR="$ENGINE_DIR/lib"
else
  LIBDIR="$ENGINE_DIR"
fi
for d in libssl.3.dylib libcrypto.3.dylib; do
  [[ -f "$LIBDIR/$d" ]] || cp "$PYSSL/$d" "$LIBDIR/$d" 2>/dev/null || true
done
# Kokoro/whisper thread counts: leave cores for the sidecar + 3 streams.
export XENON_TTS_THREADS="${XENON_TTS_THREADS:-2}"
echo "=== local stress: $* ==="
HOME="$SCRATCH" \
XENON_STRESS_MODELS="$APP_MODELS" \
XENON_STRESS_OUT="$LOCAL_OUT" \
XENON_STRESS_HOST="Mac Pro (Xeon E5-2697 v2)" \
  "$SRC/target/debug/examples/local_stress" "$@"
status=$?

echo "done. results in $LOCAL_OUT"
exit "$status"
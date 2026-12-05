#!/usr/bin/env bash
# Reflex bench harness (issue #9, spec §5/§6).
#
# Runs scripts/stress/reflex-bench.sh: downloads the reflex models (sha256
# verified against src-tauri/assets/reflex-models.json) into
# scripts/stress/out/models/, then drives src-tauri/examples/reflex_bench.rs
# (which starts the engine pack sidecar in a temp dir and runs 30 fixed
# utterances through the real Tier 0 + Tier 1 code). Output lands in
# scripts/stress/out/reflex/.
#
# No Python. Never touches the user's config, Keychain or llama-servers.
#
# Usage:
#   scripts/stress/reflex-bench.sh [model-id ...]
# Default models: qwen3-0.6b lfm3-1.7b qwen3-1.7b
# Env:
#   XENON_ENGINE_PACK   engine pack tar.gz (default: out/engine/xenon-engine-*-x86_64.tar.gz)
#   XENON_SKIP_DOWNLOAD=1  use existing model files, skip download/verify

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SRC="$ROOT/src-tauri"
OUT="$ROOT/scripts/stress/out"
MODELS="$OUT/models"
REFLEX_OUT="$OUT/reflex"
MANIFEST="$SRC/assets/reflex-models.json"

mkdir -p "$MODELS" "$REFLEX_OUT"

# --- engine pack (dev override for engine.rs) ---
if [[ -z "${XENON_ENGINE_PACK:-}" ]]; then
  XENON_ENGINE_PACK="$(ls -1 "$OUT"/engine/xenon-engine-*-x86_64.tar.gz 2>/dev/null | head -1 || true)"
fi
if [[ -z "$XENON_ENGINE_PACK" || ! -f "$XENON_ENGINE_PACK" ]]; then
  echo "error: engine pack not found (set XENON_ENGINE_PACK)" >&2
  exit 1
fi
export XENON_ENGINE_PACK
echo "engine pack: $XENON_ENGINE_PACK"

# --- manifest lookup: id -> value (fields are one-per-line pretty JSON) ---
manifest_field() { # id field
  awk -v id="$1" -v want="$2" '
    {
      if ($0 ~ /"id"[[:space:]]*:/) { n = split($0, a, "\""); cur = a[4] }
      if (cur == id && $0 ~ ("\"" want "\":")) { n = split($0, a, "\""); print a[4]; exit }
    }
  ' "$MANIFEST"
}

download_model() { # id
  local id="$1" url sha file dest
  url="$(manifest_field "$id" url)"
  sha="$(manifest_field "$id" sha256)"
  file="$(manifest_field "$id" file)"
  if [[ -z "$url" || -z "$sha" || -z "$file" ]]; then
    echo "error: model '$id' not in manifest" >&2
    return 1
  fi
  dest="$MODELS/$file"
  if [[ "${XENON_SKIP_DOWNLOAD:-0}" == "1" && -f "$dest" ]]; then
    echo "skip download ($id): $dest"
    return 0
  fi
  if [[ -f "$dest" ]]; then
    local got
    got="$(shasum -a 256 "$dest" | awk '{print $1}')"
    if [[ "$got" == "$sha" ]]; then
      echo "ok ($id): $dest (sha256 verified)"
      return 0
    fi
    echo "sha mismatch ($id); re-downloading" >&2
  fi
  echo "downloading $id -> $dest"
  curl -fL --retry 3 -C - -o "$dest.part" "$url"
  local got
  got="$(shasum -a 256 "$dest.part" | awk '{print $1}')"
  if [[ "$got" != "$sha" ]]; then
    rm -f "$dest.part"
    echo "error: sha256 mismatch for $id (expected $sha, got $got)" >&2
    return 1
  fi
  mv "$dest.part" "$dest"
  echo "ok ($id): $dest (sha256 verified)"
}

MODELS_TO_RUN=("$@")
if [[ ${#MODELS_TO_RUN[@]} -eq 0 ]]; then
  MODELS_TO_RUN=(qwen3-0.6b lfm3-1.7b qwen3-1.7b)
fi

for id in "${MODELS_TO_RUN[@]}"; do
  download_model "$id"
done

# --- build + run the Rust example per model ---
cd "$SRC"
echo "building reflex_bench example..."
cargo build --release --example reflex_bench

for id in "${MODELS_TO_RUN[@]}"; do
  file="$(manifest_field "$id" file)"
  gguf="$MODELS/$file"
  echo "=== reflex bench: $id ==="
  XENON_REFLEX_GGUF="$gguf" \
  XENON_REFLEX_MODEL_ID="$id" \
  XENON_BENCH_OUT="$REFLEX_OUT" \
    cargo run --release --example reflex_bench 2>&1 | tee "$REFLEX_OUT/reflex-$id.log"
done

echo "done. results in $REFLEX_OUT"
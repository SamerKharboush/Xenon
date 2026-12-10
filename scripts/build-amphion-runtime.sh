#!/usr/bin/env bash
# Build a relocatable, offline AmphionLive `amphion-rt` runtime pack.
#
# Required for a real artifact (nothing is guessed / invented here):
#   PYTHON_BUILD_STANDALONE_URL       pinned python-build-standalone archive URL
#   PYTHON_BUILD_STANDALONE_SHA256    pinned sha256 for that archive
# Optional:
#   PYTHON_BUILD_STANDALONE_ARCHIVE   local archive instead of downloading URL
#   PYTHON_BUILD_STANDALONE_RELEASE   python-build-standalone release tag
#   AMPHIONLIVE_REPO_DIR              checkout @ AMPHIONLIVE_REV
#   AMPHIONLIVE_REPO_URL              default: https://github.com/AmphionTeam/AmphionLive.git
#   AMPHIONLIVE_REV                   default pinned upstream commit
#   PACK_REV                          pack revision; tag suffix (`amphion-rt-r3` -> `r3`)
#                                    or branch build (`ci-<short sha>`). Never
#                                    derived from the upstream SHA.
#   OUT_DIR                           output directory (default: dist)
#
# The pinned upstream commit is AMPHIONLIVE_REV: it is recorded inside the
# pack as `amphion-rt/UPSTREAM_REV` (the release tag is the pack revision,
# never a commit hash).
#
# Output:
#   amphion-rt-<PACK_REV>/
#   xenon-amphion-rt-<PACK_REV>-arm64.tar.gz
#   xenon-amphion-rt-<PACK_REV>-arm64.tar.gz.sha256

set -euo pipefail

# Never inherit host Python state; runtime-pack verification uses clean envs.
unset PYTHONHOME PYTHONPATH PYTHONSTARTUP PYTHONUSERBASE PYTHONEXECUTABLE || true
unset PYTHONNOUSERSITE PYTHONDONTWRITEBYTECODE PYTHONUNBUFFERED || true

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SCRIPT_DIR="$ROOT/scripts"
RUNTIME_DIR="$SCRIPT_DIR/amphion-runtime"

AMPHIONLIVE_REPO_URL="${AMPHIONLIVE_REPO_URL:-https://github.com/AmphionTeam/AmphionLive.git}"
AMPHIONLIVE_REV="${AMPHIONLIVE_REV:-7899b258321d95526f1df1a522b6e7b46c6a081d}"
AMPHIONLIVE_REPO_DIR="${AMPHIONLIVE_REPO_DIR:-}"
PACK_REV="${PACK_REV:-local}"
PYTHON_BUILD_STANDALONE_URL="${PYTHON_BUILD_STANDALONE_URL:-https://github.com/astral-sh/python-build-standalone/releases/download/20261208/cpython-3.12.16%2B20261208-aarch64-apple-darwin-install_only.tar.gz}"
PYTHON_BUILD_STANDALONE_SHA256="${PYTHON_BUILD_STANDALONE_SHA256:-2489be68bae32f9537f3eea1942f975db9dde5d7b75da35e94adca97657e3c90}"
PYTHON_BUILD_STANDALONE_ARCHIVE="${PYTHON_BUILD_STANDALONE_ARCHIVE:-}"
PYTHON_BUILD_STANDALONE_RELEASE="${PYTHON_BUILD_STANDALONE_RELEASE:-20261208}"
OUT_DIR="${OUT_DIR:-$ROOT/dist}"

need() { # command
  command -v "$1" >/dev/null 2>&1 || { echo "error: $1 not found" >&2; exit 1; }
}
die() { echo "error: $*" >&2; exit 1; }

[[ "$(uname -s)" == "Darwin" ]] || die "AmphionLive runtime pack requires macOS"
[[ "$(uname -m)" == "arm64" ]] || die "AmphionLive needs an Apple Silicon Mac"
[[ -n "$PYTHON_BUILD_STANDALONE_URL" || -n "$PYTHON_BUILD_STANDALONE_ARCHIVE" ]] || \
  die "PYTHON_BUILD_STANDALONE_URL or PYTHON_BUILD_STANDALONE_ARCHIVE is required"
[[ -n "$PYTHON_BUILD_STANDALONE_SHA256" ]] || die "PYTHON_BUILD_STANDALONE_SHA256 is required"
[[ "$PYTHON_BUILD_STANDALONE_SHA256" =~ ^[0-9a-fA-F]{64}$ ]] || die "PYTHON_BUILD_STANDALONE_SHA256 must be 64 hex chars"
[[ -f "$RUNTIME_DIR/requirements.lock" ]] || die "missing $RUNTIME_DIR/requirements.lock"
[[ -f "$RUNTIME_DIR/requirements-mlx-audio.lock" ]] || die "missing $RUNTIME_DIR/requirements-mlx-audio.lock"
# PACK_REV becomes the artifact name and release-note identity; keep it a
# single safe path component (tag suffix or `ci-<short sha>`).
[[ "$PACK_REV" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die "PACK_REV must match [A-Za-z0-9][A-Za-z0-9._-]*: $PACK_REV"

need tar
need git
need curl
need uv
need tr
need awk
need sed
need find
need wc

if command -v sha256sum >/dev/null 2>&1; then
  sha256_file() { sha256sum "$1" | awk '{print $1}'; }
elif command -v shasum >/dev/null 2>&1; then
  sha256_file() { shasum -a 256 "$1" | awk '{print $1}'; }
else
  die "sha256sum or shasum not found"
fi

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

# --- pinned relocatable CPython 3.12 ---------------------------------------
if [[ -n "$PYTHON_BUILD_STANDALONE_ARCHIVE" ]]; then
  PYTHON_ARCHIVE="$PYTHON_BUILD_STANDALONE_ARCHIVE"
  [[ -f "$PYTHON_ARCHIVE" ]] || die "PYTHON_BUILD_STANDALONE_ARCHIVE not found: $PYTHON_ARCHIVE"
else
  PYTHON_ARCHIVE="$WORK/python-build-standalone.tar.gz"
  echo "downloading pinned python-build-standalone..."
  curl -fL --retry 5 -o "$PYTHON_ARCHIVE" "$PYTHON_BUILD_STANDALONE_URL"
fi

actual_sha="$(sha256_file "$PYTHON_ARCHIVE")"
expected_sha="$(printf '%s' "$PYTHON_BUILD_STANDALONE_SHA256" | tr 'A-F' 'a-f')"
[[ "$actual_sha" == "$expected_sha" ]] || \
  die "python-build-standalone sha256 mismatch: expected $expected_sha got $actual_sha"

PY_EXTRACT="$WORK/python-extract"
mkdir -p "$PY_EXTRACT"
tar -xzf "$PYTHON_ARCHIVE" -C "$PY_EXTRACT"
if [[ -x "$PY_EXTRACT/python/bin/python3" ]]; then
  PYTHON_HOME="$PY_EXTRACT/python"
elif [[ -x "$PY_EXTRACT/bin/python3" ]]; then
  PYTHON_HOME="$PY_EXTRACT"
elif [[ -x "$PY_EXTRACT/python3" ]]; then
  PYTHON_HOME="$PY_EXTRACT"
else
  die "could not find extracted python3 in python-build-standalone archive"
fi

# Verify CPython 3.12 relocatability markers; actual relocation verification
# runs against the packed output below, not only this extracted staging dir.
"$PYTHON_HOME/bin/python3" - <<'PY'
import sys
if sys.version_info[:2] != (3, 12):
    raise SystemExit(f"need CPython 3.12, got {sys.version}")
print(sys.version)
PY

# --- pinned upstream AmphionLive source ------------------------------------
if [[ -z "$AMPHIONLIVE_REPO_DIR" ]]; then
  AMPHIONLIVE_REPO_DIR="$WORK/AmphionLive"
  git clone "$AMPHIONLIVE_REPO_URL" "$AMPHIONLIVE_REPO_DIR"
  git -C "$AMPHIONLIVE_REPO_DIR" checkout "$AMPHIONLIVE_REV"
fi
[[ -d "$AMPHIONLIVE_REPO_DIR/mac/amphionlive_mlx" ]] || die "AmphionLive mac/amphionlive_mlx not found"
[[ -f "$AMPHIONLIVE_REPO_DIR/mac/run_wav.py" ]] || die "AmphionLive mac/run_wav.py not found"

if [[ -d "$AMPHIONLIVE_REPO_DIR/.git" ]]; then
  checkout_rev="$(git -C "$AMPHIONLIVE_REPO_DIR" rev-parse HEAD)"
  [[ "$checkout_rev" == "$AMPHIONLIVE_REV" ]] || die "AmphionLive checkout $checkout_rev != pinned $AMPHIONLIVE_REV"
fi

# --- pack-local runtime ------------------------------------------------------
PACK="$WORK/amphion-rt-$PACK_REV"
RUNTIME="$PACK/amphion-rt"
SITE_PACKAGES="$RUNTIME/site-packages"
mkdir -p "$RUNTIME" "$SITE_PACKAGES" "$RUNTIME/mac" "$PACK"

# Copy relocatable CPython itself. No host Python / PYTHONPATH is used.
cp -R "$PYTHON_HOME" "$RUNTIME/python"
PYTHON_HOME="$RUNTIME/python"
PYTHON_BIN="$PYTHON_HOME/bin/python3"

# `AmphionServer` sets PYTHONPATH=site-packages, not `mac`, so install the
# upstream pure-Python package into pack-local site-packages. Keep `mac/` too:
# it includes `run_wav.py` and upstream macOS helpers; nothing runs host Python.
cp -R "$AMPHIONLIVE_REPO_DIR/mac/amphionlive_mlx" "$SITE_PACKAGES/"
cp "$AMPHIONLIVE_REPO_DIR/mac/run_wav.py" "$RUNTIME/mac/run_wav.py"
mkdir -p "$RUNTIME/mac"
if [[ -d "$AMPHIONLIVE_REPO_DIR/mac/assets" ]]; then
  cp -R "$AMPHIONLIVE_REPO_DIR/mac/assets" "$RUNTIME/mac/assets"
fi
if [[ -f "$AMPHIONLIVE_REPO_DIR/mac/convert.py" ]]; then
  cp "$AMPHIONLIVE_REPO_DIR/mac/convert.py" "$RUNTIME/mac/convert.py"
fi

# Relocatable pure + native wheels. Hashes pin every package + artifact in
# `requirements.lock`; `--require-hashes` refuses unpinned / unknown packages.
export UV_MACOS_VERSION="${UV_MACOS_VERSION:-14}"
uv pip install \
  --python "$PYTHON_BIN" \
  --target "$SITE_PACKAGES" \
  --require-hashes \
  -r "$RUNTIME_DIR/requirements.lock"

# mlx-audio goes in separately, --no-deps: its declared deps cover backends
# and extras this pack never imports (sounddevice/miniaudio/librosa/...).
# Everything its Qwen3-TTS import path needs is in the main lock above.
uv pip install \
  --python "$PYTHON_BIN" \
  --target "$SITE_PACKAGES" \
  --require-hashes \
  --no-deps \
  -r "$RUNTIME_DIR/requirements-mlx-audio.lock"

# `pip check`, run in a cleared environment with only pack-local discovery.
# Complaints about mlx-audio's deliberately uninstalled declared deps are
# expected and filtered out; anything else failing here fails the build.
# (The full-path import test below is the stronger gate.)
if "$PYTHON_BIN" -m pip --version >/dev/null 2>&1; then
  pip_check_out="$(env -i PYTHONPATH="$SITE_PACKAGES" PYTHONNOUSERSITE=1 PATH="$PYTHON_HOME/bin:/usr/bin:/bin" "$PYTHON_BIN" -m pip check 2>&1 || true)"
  unexpected="$(printf '%s\n' "$pip_check_out" | grep -vE '^mlx-audio[[:space:]]' || true)"
  if [[ -n "$unexpected" ]]; then
    printf '%s\n' "$pip_check_out" >&2
    die "pip check failed (see above)"
  fi
  echo "pip check: clean apart from expected mlx-audio --no-deps lines"
else
  echo "note: pack python has no pip; skipping pip check (import test below still gates)"
fi

# `mac/run_wav.py` is required verification material shipped in `amphion-rt`.
[[ -f "$RUNTIME/mac/run_wav.py" ]] || die "mac/run_wav.py missing from runtime pack"

# Record the pinned upstream commit inside the pack (release notes repeat it).
printf '%s\n' "$AMPHIONLIVE_REV" > "$RUNTIME/UPSTREAM_REV"

# Hard verification against the *packed* tree, not a source checkout. This
# exercises the full server import path `--talker-backend mlx-audio` uses:
# `mlx`, `mlx-lm`, `mlx-audio`, the Qwen3-TTS model class, the AmphionLive
# talker backend (scipy/transformers), AmphionLive server imports, and
# pack-local Python without inherited PYTHON* / HOME. A missing dep fails
# the build here, not the user at first launch.
env -i \
  PYTHONHOME="$PYTHON_HOME" \
  PYTHONPATH="$SITE_PACKAGES" \
  PYTHONNOUSERSITE=1 \
  PYTHONDONTWRITEBYTECODE=1 \
  PYTHONUNBUFFERED=1 \
  PATH="$PYTHON_HOME/bin:/usr/bin:/bin" \
  "$PYTHON_BIN" - <<'PY'
import mlx.core as mx
import mlx_lm
import mlx_audio
import amphionlive_mlx.server
from amphionlive_mlx.talker import MlxAudioTalkerBackend
from mlx_audio.tts.models.qwen3_tts.qwen3_tts import Model as Qwen3TTSModel
from mlx_audio.tts.utils import load_model as mlx_audio_load_model
print("mx.default_device:", mx.default_device())
print("qwen3-tts model class:", Qwen3TTSModel.__name__)
print("mlx-audio talker backend:", MlxAudioTalkerBackend.__name__)
PY

# Verify relocation by copying the packed runtime to another directory with a
# clean environment and repeating imports + `mx.default_device`.
RELOCATED="$WORK/relocated-amphion-rt"
mkdir -p "$RELOCATED"
cp -R "$RUNTIME" "$RELOCATED/amphion-rt"
RELOCATED="$RELOCATED/amphion-rt"
RELOCATED_PYTHON="$RELOCATED/python"
RELOCATED_SITE="$RELOCATED/site-packages"
env -i \
  PYTHONHOME="$RELOCATED_PYTHON" \
  PYTHONPATH="$RELOCATED_SITE" \
  PYTHONNOUSERSITE=1 \
  PYTHONDONTWRITEBYTECODE=1 \
  PYTHONUNBUFFERED=1 \
  PATH="$RELOCATED_PYTHON/bin:/usr/bin:/bin" \
  "$RELOCATED_PYTHON/bin/python3" - <<'PY'
import mlx.core as mx
import mlx_lm
import mlx_audio
import amphionlive_mlx.server
from amphionlive_mlx.talker import MlxAudioTalkerBackend
from mlx_audio.tts.models.qwen3_tts.qwen3_tts import Model as Qwen3TTSModel
from mlx_audio.tts.utils import load_model as mlx_audio_load_model
print("relocated mx.default_device:", mx.default_device())
print("relocated qwen3-tts model class:", Qwen3TTSModel.__name__)
PY

# License scan + preservation. Stop on missing generated package RECORD files;
# copy package + project license/notice files into `LICENSES/`; retain generated
# `.dist-info/RECORD`, `.dist-info/LICENSE*`, `.dist-info/NOTICE*`.
LICENSES="$RUNTIME/LICENSES"
mkdir -p "$LICENSES"
if [[ -z "$(find "$SITE_PACKAGES" -maxdepth 2 -type f -name RECORD -path '*.dist-info/RECORD' -print -quit)" ]]; then
  die "no .dist-info/RECORD files found in generated site-packages"
fi

while IFS= read -r -d '' f; do
  cp "$f" "$LICENSES/$(basename "$f").$(basename "$(dirname "$f")")"
done < <(find "$SITE_PACKAGES" -maxdepth 3 -type f \( -name 'LICENSE*' -o -name 'NOTICE*' -o -name 'LICENCE*' \) -print0)
while IFS= read -r -d '' f; do
  cp "$f" "$LICENSES/$(basename "$f").$(basename "$(dirname "$f")")"
done < <(find "$AMPHIONLIVE_REPO_DIR" -maxdepth 3 -type f \( -name 'LICENSE*' -o -name 'NOTICE*' -o -name 'LICENCE*' \) -print0)
if [[ -d "$AMPHIONLIVE_REPO_DIR/LICENSES" ]]; then
  cp -R "$AMPHIONLIVE_REPO_DIR/LICENSES/." "$LICENSES/"
fi
if [[ -d "$PYTHON_HOME" ]]; then
  while IFS= read -r -d '' f; do
    cp "$f" "$LICENSES/$(basename "$f").python-build-standalone"
  done < <(find "$PYTHON_HOME" -maxdepth 3 -type f \( -name 'LICENSE*' -o -name 'NOTICE*' -o -name 'LICENCE*' \) -print0)
fi

# Keep a manifest for CI license scan / release review.
{
  echo "# AmphionLive runtime-pack license scan"
  echo "pack_rev=$PACK_REV"
  echo "upstream_rev=$AMPHIONLIVE_REV"
  echo "python_build_standalone_release=${PYTHON_BUILD_STANDALONE_RELEASE:-unspecified}"
  echo
  echo "## .dist-info/RECORD count"
  find "$SITE_PACKAGES" -maxdepth 2 -type f -name RECORD -path '*.dist-info/RECORD' -print | wc -l
  echo
  echo "## License / notice files copied"
  find "$LICENSES" -type f -print | sort | sed "s#^$LICENSES/##"
} > "$LICENSES/SCAN.txt"

# ---------------------------------------------------------------- artifact ---
mkdir -p "$OUT_DIR"
ARTIFACT_BASE="xenon-amphion-rt-$PACK_REV-arm64.tar.gz"
ARTIFACT="$OUT_DIR/$ARTIFACT_BASE"
PACKED_ROOT_NAME="amphion-rt-$PACK_REV"
mv "$RUNTIME" "$WORK/amphion-rt"
mkdir -p "$WORK/package/$PACKED_ROOT_NAME"
mv "$WORK/amphion-rt" "$WORK/package/$PACKED_ROOT_NAME/amphion-rt"

# Build a runtime-root archive: the tar root is `amphion-rt/` (inside it:
# `python`, `site-packages`, `mac`, `LICENSES`, `UPSTREAM_REV`). `pack.rs`
# extracts it and merges the single top dir into its `amphion-rt` component
# directory, which is the layout `src-tauri/src/amphion.rs` spawns against:
# `amphion-rt/python/bin/python`, `PYTHONHOME=…/python`,
# `PYTHONPATH=…/site-packages`, CWD `amphion-rt`, module `amphionlive_mlx.server`,
# `mac/run_wav.py`. Both nested and direct extraction layouts are documented in
# ADR-0013; the nested root dir is named by PACK_REV, not the upstream SHA.
tar -czf "$ARTIFACT" -C "$WORK/package/$PACKED_ROOT_NAME" amphion-rt

(
  cd "$OUT_DIR"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$ARTIFACT_BASE" > "$ARTIFACT_BASE.sha256"
  else
    shasum -a 256 "$ARTIFACT_BASE" > "$ARTIFACT_BASE.sha256"
  fi
)

echo "built: $ARTIFACT"
echo "sha256: $ARTIFACT.sha256"
echo "amphion-rt sha256 TODO: verify published artifact sha256, file, url, size; no value invented here."

# Pack sizes, printed for the job summary (target: < 600 MB unpacked).
UNPACKED_BYTES="$(du -sk "$WORK/package/$PACKED_ROOT_NAME/amphion-rt" | awk '{print $1 * 1024}')"
TARBALL_BYTES="$(stat -f%z "$ARTIFACT")"
echo "unpacked pack size: $UNPACKED_BYTES bytes"
echo "tarball size: $TARBALL_BYTES bytes"
if [[ "$UNPACKED_BYTES" -gt 629145600 ]]; then
  echo "::warning::unpacked amphion-rt pack is $UNPACKED_BYTES bytes, over the 600 MB target"
fi
if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
  {
    echo "### amphion-rt pack sizes"
    echo "| field | value |"
    echo "| --- | --- |"
    echo "| unpacked_size_bytes | $UNPACKED_BYTES |"
    echo "| tarball_size_bytes | $TARBALL_BYTES |"
  } >> "$GITHUB_STEP_SUMMARY"
fi

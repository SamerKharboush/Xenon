#!/usr/bin/env bash
# Download the models Xenon needs: whisper.cpp ggml STT (main + tiny wake model)
# and the Silero VAD, plus the Kokoro neural TTS voice, into
# ~/Library/Application Support/com.xenon.app/models/. Skips files already
# present.
#
# Sources:
#   - ggerganov/whisper.cpp HuggingFace repo (STT)
#   - ggml-org/whisper-vad HuggingFace repo (Silero VAD)
#   - k2-fsa/sherpa-onnx releases (Kokoro)
#
# NOTE: not run automatically — invoke manually before first launch if you
# don't already have the models under ~/models/whisper/. The app itself can now
# download everything in-app (Local pack); this script remains for developers.
#
# When `jq` is available, URLs + sha256 + size are read from
# src-tauri/assets/pack-manifest.json (the single source of truth); otherwise
# the pinned values below are used unchanged.
set -euo pipefail

DEST="${HOME}/Library/Application Support/com.xenon.app/models"
REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
MANIFEST="${REPO_ROOT}/src-tauri/assets/pack-manifest.json"

WHISPER_BASE="https://huggingface.co/ggerganov/whisper.cpp/resolve/main"
VAD_BASE="https://huggingface.co/ggml-org/whisper-vad/resolve/main"

mkdir -p "${DEST}"

fail() {
  echo "error: $*" >&2
  exit 1
}

# comp(id) -> shell-safe fields for a pack-manifest component (requires jq).
manifest_field() { # <id> <field>
  jq -r --arg id "$1" --arg field "$2" \
    '.components[] | select(.id == $id) | .[$field] // empty' "${MANIFEST}"
}

have_jq() { command -v jq >/dev/null 2>&1 && [[ -f "${MANIFEST}" ]]; }

# fetch <url> <file> [sha256]
fetch() {
  local url="$1" file="$2" sha="${3:-}"
  if [[ -f "${DEST}/${file}" ]]; then
    echo "skip (present): ${file}"
    return
  fi
  echo "fetch: ${file} -> ${DEST}/${file}"
  local tmp="${DEST}/${file}.part"
  curl -L --fail --retry 3 -o "${tmp}" "${url}" \
    || { rm -f "${tmp}"; fail "failed to download ${url}"; }
  if [[ -n "${sha}" ]]; then
    local got
    got="$(shasum -a 256 "${tmp}" | awk '{print $1}')"
    [[ "${got}" == "${sha}" ]] || { rm -f "${tmp}"; fail "sha256 mismatch for ${file}: got ${got} want ${sha}"; }
  fi
  mv "${tmp}" "${DEST}/${file}"
}

# component <id> -> prints "<url>\t<sha256>\t<file>"
component_src() {
  local id="$1"
  if have_jq; then
    jq -r --arg id "$id" \
      '.components[] | select(.id == $id) | [.url, .sha256, .file] | @tsv' "${MANIFEST}"
  else
    echo ""
  fi
}

# --- STT (whisper base.en) ---
id_stt="stt-whisper-base-en"
if [[ -n "$(component_src "${id_stt}")" ]]; then
  IFS=$'\t' read -r url sha file <<< "$(component_src "${id_stt}")"
else
  url="${WHISPER_BASE}/ggml-base.en.bin"; sha="a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002"; file="ggml-base.en.bin"
fi
fetch "${url}" "${file}" "${sha}"

# --- Wake-word model: tiny.en keeps the main STT model unloaded until a wake fires. ---
id_wake="wake-whisper-tiny-en"
if [[ -n "$(component_src "${id_wake}")" ]]; then
  IFS=$'\t' read -r url sha file <<< "$(component_src "${id_wake}")"
else
  url="${WHISPER_BASE}/ggml-tiny.en.bin"; sha="921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"; file="ggml-tiny.en.bin"
fi
fetch "${url}" "${file}" "${sha}"

# --- Silero VAD ---
id_vad="vad-silero-v6.2.0"
if [[ -n "$(component_src "${id_vad}")" ]]; then
  IFS=$'\t' read -r url sha file <<< "$(component_src "${id_vad}")"
else
  url="${VAD_BASE}/ggml-silero-v6.2.0.bin"; sha="2aa269b785eeb53a82983a20501ddf7c1d9c48e33ab63a41391ac6c9f7fb6987"; file="ggml-silero-v6.2.0.bin"
fi
fetch "${url}" "${file}" "${sha}"

# --- Neural TTS voice (Kokoro multi-language v1.0, English + Chinese). ---
# Ships the lexicons sherpa-onnx 2.0 requires for Kokoro. The older
# kokoro-en-v0_19 stays usable only as a `say` fallback if already installed.
id_tts="tts-kokoro-multi-v1_0"
KOKORO_DIR="${DEST}/kokoro-multi-lang-v1_0"
if [[ -f "${KOKORO_DIR}/model.onnx" && -f "${KOKORO_DIR}/lexicon-us-en.txt" ]]; then
  echo "skip (present): kokoro-multi-lang-v1_0"
else
  echo "fetch: kokoro-multi-lang-v1_0 -> ${KOKORO_DIR}"
  if [[ -n "$(component_src "${id_tts}")" ]]; then
    IFS=$'\t' read -r url sha file <<< "$(component_src "${id_tts}")"
  else
    url="https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2"
    sha="60703707bc05ccd48d60e1eb723f38b07d6e474795a0b6a588d7220400e0f7a4"
    file="kokoro-multi-lang-v1_0.tar.bz2"
  fi
  local_tar="${DEST}/${file}"
  curl -L --fail --retry 3 -o "${local_tar}" "${url}" \
    || { rm -f "${local_tar}"; fail "failed to download kokoro-multi-lang-v1_0"; }
  if [[ -n "${sha}" ]]; then
    got="$(shasum -a 256 "${local_tar}" | awk '{print $1}')"
    [[ "${got}" == "${sha}" ]] || { rm -f "${local_tar}"; fail "sha256 mismatch for kokoro tarball"; }
  fi
  tar -xjf "${local_tar}" -C "${DEST}" \
    || { rm -f "${local_tar}"; fail "failed to unpack kokoro-multi-lang-v1_0"; }
  rm -f "${local_tar}"
fi

echo "done."

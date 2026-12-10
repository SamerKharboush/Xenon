# Third-Party Notices

## AmphionLive-1.0 + `amphion-rt` (optional, not bundled)

Xenon can download optional AmphionLive-1.0 full-duplex voice + agent packs on
Apple Silicon. Nothing is bundled in this repository or app; pipeline remains
default. No artifact, pinned URL, sha256, size, or invented hash is claimed.

- **AmphionLive source runtime:** https://github.com/AmphionTeam/AmphionLive @
  `7899b258321d95526f1df1a522b6e7b46c6a081d`, pack-local only in downloaded
  `amphion-rt`; review upstream `LICENSE*`, `NOTICE*`, `LICENSES/`.
- **Relocatable CPython 3.12:** python-build-standalone; pinned URL + sha256
  required by `scripts/build-amphion-runtime.sh`; preserve Python + package
  licenses / notices; scan generated `.dist-info/RECORD`.
- **Python packages:** `mlx`, `mlx-lm`, `mlx-audio`, NumPy, SciPy, safetensors,
  soundfile, Transformers, Hugging Face Hub, FastAPI, Uvicorn, WebSockets, plus
  transitive packages pinned + hashed in
  `scripts/amphion-runtime/requirements.lock`; preserve each `.dist-info`
  license / notice; `pip check`.
- **`amphion-1.7b`:** `AmphionLive/AmphionLive-1.0-1.7B-MLX-4bit` @
  `1e7fdecbdff1a56f3c456e76f87b11258f212919`; review upstream model license.
- **`amphion-4b`:** `AmphionLive/AmphionLive-1.0-4B-MLX-4bit` @
  `3bba4cb7d70af540fda3fcaeba8b416eff425247`; review upstream model license.
- **`amphion-9b`:** `AmphionLive/AmphionLive-1.0-9B-MLX-4bit` @
  `6381356f3e4b949c771a06bf9ffbcf9768551999`; review upstream model license.
- **`amphion-talker-qwen3tts`:**
  `mlx-community/Qwen3-TTS-12Hz-0.6B-CustomVoice-4bit` @
  `08c72cad5e2fd0f41730c8bd1f28149585e46361`, voice `serena`; review Qwen3-TTS
  + model-card license. Do not assume Qwen license covers model weights.

`amphion-rt` runtime pack `r3` (first published revision):
`xenon-amphion-rt-r3-arm64.tar.gz`; sha256
`97388c0dca12e2948529629063400503e191e60dbd54b0b42bde4edba9d50e0a`;
size 126247663; URL
`https://github.com/SamerKharboush/Xenon/releases/download/amphion-rt-r3/xenon-amphion-rt-r3-arm64.tar.gz`;
licence mixed permissive CPython PSF-2.0 + deps per `LICENSES/` in the pack;
see `LICENSES/` + `THIRD_PARTY_NOTICES.md` anchors in the runtime pack;
licence_url →
`https://github.com/SamerKharboush/Xenon/releases/tag/amphion-rt-r3`.

## Kyutai Pocket-TTS Model (optional)

Xenon can download the **sherpa-onnx-pocket-tts-int8-2026-01-26** model from
the sherpa-onnx releases (optional voice, not installed by default). The model
files are not bundled in this repository.

- **Source:** https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/sherpa-onnx-pocket-tts-int8-2026-01-26.tar.bz2
- **Model weights:** Kyutai (https://huggingface.co/kyutai/pocket-tts), CC-BY-4.0
- **ONNX export:** KevinAHM (https://github.com/KevinAHM/pocket-tts-onnx-export)
- **License text:** https://creativecommons.org/licenses/by/4.0/

## Kokoro TTS Model

Xenon downloads the **kokoro-multi-lang-v1_0** model from the sherpa-onnx
releases. The model files and lexicons are not bundled in this repository.

- **Source:** https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models/kokoro-multi-lang-v1_0.tar.bz2
- **License:** Apache License 2.0
- **License text:** https://www.apache.org/licenses/LICENSE-2.0

## sherpa-onnx

Xenon links against the **sherpa-onnx** Rust crate and its prebuilt native
libraries for offline text-to-speech.

- **Source:** https://github.com/k2-fsa/sherpa-onnx
- **License:** Apache License 2.0
- **License text:** https://www.apache.org/licenses/LICENSE-2.0

## pet-mochi Sprites

The sprite artwork in `src/sprites/` is derived from the **pet-mochi** project.

- **Source:** https://github.com/cskwork/pet-mochi
- **Copyright:** Copyright (c) 2026 cskwork
- **License:** MIT License

### MIT License Text

```
MIT License

Copyright (c) 2026 cskwork

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```
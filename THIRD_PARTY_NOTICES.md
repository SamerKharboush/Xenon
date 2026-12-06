# Third-Party Notices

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
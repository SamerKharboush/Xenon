# Tiny local "reflex" tier with escalation: engines, models, routing, providers

Date: 2026-12-04
Scope: research only. No code changed. Every factual claim carries a source number `[n]` that resolves in **Sources** at the end. `[L]` means **measured locally on the developer machine on 2026-12-04** (commands are in Appendix A). Anything marked **(estimate)** is my extrapolation, not a measurement or a published number.

---

## TL;DR

1. **Engine: llama.cpp `llama-server` as a managed sidecar process. Keep ADR-0003 (OpenAI-compatible HTTP only).** It already does OpenAI tool calls (`--jinja`), schema-constrained JSON/grammars, `logprobs`, runtime LoRA, prompt-prefix caching, draft-model speculative decoding and multi-model router mode [6][7][8]. Xenon's `OpenAICompatProvider` already talks to it (the user's `:8080` server is a llama-server [L]). Embedding `llama-cpp-2` would add a second code path, and it builds **SSE-only ggml on x86_64 by default** (details in §1).
2. **Build our own x86_64 llama-server. Do not ship upstream's `macos-x64` release.** Upstream builds that asset on a GitHub `macos-15-intel` runner with no `GGML_NATIVE=OFF` [3]. `GGML_NATIVE` defaults to ON [1], so the binary is probably tuned to the runner's CPU, which likely has AVX2 (inference, not tested on the Xeon). ggml has a ready-made **`ivybridge` variant (SSE4.2 + AVX + F16C)** [2]. That matches the Xeon E5-2697 v2 exactly: it **does** have F16C (`sysctl` [L]). The brief said it had no F16C; that was wrong. It has no AVX2 and no FMA.
3. **On Intel Macs with AMD GPUs, run the reflex tier CPU-only with `--device none`.** Upstream Metal silently produces garbage on AMD dGPUs. Both issues were closed as stale with no fix [11][12]. Here, stock Metal on the FirePro D700 decoded Qwen3-0.6B at **3.6 tok/s, against 56.6 tok/s on the CPU** [L]. `-ngl 0` alone may still let the GPU do some work [5].
4. **A 0.6B model is fast enough on the Ivy Bridge Xeon. A 1.7B is acceptable. 4B is too slow for "reflex".** Measured on CPU, 12 threads [L]:
   - Qwen3-0.6B Q8_0: prompt processing 188 tok/s, decode 57 tok/s.
   - Qwen3-4B Q4_K_M: prompt processing 30 tok/s, decode 14 tok/s.

   A warm-cache reflex tool call works out to about 0.7 s for 0.6B and about 1.3 s for 1.7B **(estimate)**. **Prompt-prefix caching is mandatory.** An uncached 1.5k-token tool prefix alone costs about 8 s on 0.6B **(estimate from measured prompt speed)**.
5. **Reflex model, by license:**
   - **Apache-2.0 default:** Qwen3-0.6B or Qwen3-1.7B [41], later with a Xenon-specific LoRA.
   - **Best vendor-reported tool calling:** LFM3-1.7B, BFCL V4 71.39 [33]. It uses the **LFM Open License v1.0**: free for commercial use only below $10M annual revenue, and above that the commercial grant does not apply [34]. It also needs llama.cpp ≥ b11960 [38]. The local build fails with `unknown model architecture: 'lfm3'` [L].
6. **Models to avoid for a shippable MIT app:**
   - Hammer2.1 and xLAM-2-1b: CC-BY-NC-4.0 [52][53].
   - Arch-Router-1.5B: commercial use needs a separate DigitalOcean license, plus a "Built with DigitalOcean" notice [40].
   - Moondream 3: Business Source License 1.1 [46].
   - Supra-Router-51M (the model behind "Tumnus"): no license declared, trained on 992 rows [31].
7. **Routing policy needs no router model on day 1.** The tiers are:
   - **T0:** deterministic intent rules map straight onto existing tools (`open`, `switch_app`, `hotkey`, `scroll`, …).
   - **T1:** the reflex model with a small tool subset, `tool_choice=required`, grammar-constrained arguments, `logprobs`, and an explicit `escalate` tool.
   - **T2:** the existing big-model agent loop.

   Escalation triggers on invalid JSON or schema failure, low token probability, tool error or failed verification, vision needed, a "think/plan" cue, or more than 2 reflex steps. This is the AutoMix/FrugalGPT cascade pattern [62][63], with thresholds calibrated from local logs. A learned router (RouteLLM-style [60]) comes later, trained on those logs.
8. **Providers: no non-OpenAI adapter is strictly needed, and LiteLLM is unnecessary.** LiteLLM is Python [61], which ADR-0001 rules out. Every listed provider exposes `/v1/chat/completions` with tools.
   - **Anthropic's compat layer is "not … production-ready"** [70]. It ignores `strict` and `logprobs` [70].
   - **Claude 4.7+ returns 400 for any `temperature` below 1** [70]. Xenon sends 0.2, 0.8 and 0.0 (`agent.rs:344`, `agent.rs:371`, `grounding.rs:44`), so it is likely broken against those models today.
9. **Audio: sherpa-onnx (already a dependency) has pre-converted int8 packages for Parakeet TDT 0.6B v3, Qwen3-ASR-0.6B and Pocket-TTS** [25]. Those are the cheapest upgrades to the voice lane. NeuDecide (43 MB, audio straight to a tool call, Apache-2.0) is real [30]. It is ONNX-based and gated, and recommends at most 10 tools [30]. ONNX Runtime upstream no longer ships macOS x86_64 wheels (1.32.0 has only arm64) [19]. Treat it as an experiment, not a dependency.
10. **Sizes:**
    - The DMG stays at about 65 MB if the engine is a download-on-enable "engine pack". A llama-server build is about 21 MB per architecture here (x86_64, Metal on) [L].
    - Reflex model download: about 0.4–1.1 GB (Qwen3-0.6B Q4–Q8, or a 1.7B Q4_K_M) [L].
    - RAM: under 1 GB for 0.6B, about 1.5 GB for 1.7B **(estimate: file size plus KV cache)**.

---

## 0. What Xenon looks like today (from the repo)

- **Provider Hub:** `provider.rs` has `OpenAICompatProvider` (reqwest, SSE streaming, tool-call accumulation) and `FallbackProvider` (ordered profiles; moves on after connect error, timeout or 5xx). `ChatRequest` carries `model`, `messages`, `tools`, `stream`, `temperature` and `max_tokens`. It has **no** `tool_choice`, `response_format` or `logprobs` fields. ADR-0003 already names the `Provider` trait as the seam where native inference can drop in later.
- **Roles:** `config.rs` `AgentRoles { chat, agent, vision }` maps roles to profiles. `runtime.rs` builds a `FallbackProvider` chain per role, and grounding uses the vision profile.
- **Agent loop:** `agent.rs` is a hand-rolled ReAct loop (ADR-0004), with native tool calls or JSON text actions and a `max_steps` cap. Built-in tools in `tools.rs`: `click`, `done`, `drag`, `fail`, `frontmost_app`, `hotkey`, `list_windows`, `look`, `open`, `press_keys`, `remember`, `scroll`, `switch_app`, `type_text`, `wait`. Web tools (ADR-0008) and MCP tools are added on top.
- **Voice:**
  - Wake word: `ggml-tiny.en` on VAD-gated segments, then a fuzzy match (`voice.rs::match_wake`).
  - STT: whisper-rs 0.16 with Metal. `config.rs` notes "on Intel the GPU backend is broken for large models", so Intel uses `base.en` on the CPU.
  - TTS: sherpa-onnx 2.0.1 Kokoro (ADR-0005).
- **Presets** (`presets.rs`):
  - Local: LM Studio `:1234`, ToshLLM `:8080`, XeonLLM `:18140`, Ollama `:11434`, 9router `:20128`.
  - Cloud: OpenAI, NVIDIA, Anthropic, Gemini compat, OpenRouter.
- **Local machine [L]:**
  - Hardware: Xeon E5-2697 v2, 64 GB, 2× FirePro D700 (6 GB, "Metal 2", `MTLGPUFamilyCommon3`, no simdgroup matmul).
  - `:8080` runs `~/llama.cpp/build-metal/bin/llama-server -m Qwen3-14B-Q4_K_M.gguf -ngl 0 -t 12 -c 8192`.
  - That build is commit `3d82ef6` (2026-09-20), with `GGML_NATIVE=ON` and `GGML_METAL=ON`.

---

## 1. Engines

### 1.1 Comparison table

| Engine | License | Latest release | Intel Mac, no AVX2 | Metal on AMD (Intel Mac) | Apple Silicon | GGUF | Tool calls / constrained JSON | Embed vs sidecar | Size added |
|---|---|---|---|---|---|---|---|---|---|
| **llama.cpp / llama-server** | MIT [72] | v1.1.1 = b12977, 2026-12-04 [4] | **Yes, via `GGML_AVX=ON GGML_F16C=ON GGML_NATIVE=OFF`, or `GGML_BACKEND_DL` + `GGML_CPU_ALL_VARIANTS` with built-in `sandybridge`/`ivybridge` variants** [1][2]. Upstream's `macos-x64` asset is built with native defaults on a CI runner [3], so it is unsafe to assume it runs here (untested). | Builds and runs, but **silent garbage on AMD dGPUs** in upstream (issues closed stale, no fix) [11][12]. Here: 3.6 tok/s decode [L]. The user's own GPL fork XeonLLM patches 64-wide GCN kernels and reports Qwen3-8B at 10.25 tok/s on one D700 [76]. | Yes, Metal is on by default [5] | Native | OpenAI tools with `--jinja`, native and generic handlers [7]. `response_format` JSON / `json_schema`, GBNF `grammar` [6]. `logprobs`/`top_logprobs` on chat completions [8] | Sidecar (`llama-server`) or embed via bindings | About 21 MB per arch for the server plus dylibs, x86_64 Metal build [L] |
| **llama-cpp-2** (Rust bindings) | MIT / Apache-2.0 [15] | 0.1.161, 2026-11-03 [14] | **Default x86_64 build is SSE-only.** `build.rs` sets `GGML_NATIVE=OFF` and maps only Rust `target_feature`s (avx, f16c, fma…) to `GGML_*` [15]. The default `x86_64-apple-darwin` features stop at SSE4.1 [L]. Fix: build with `-C target-feature=+avx,+f16c` or the `dynamic-backends` feature (which turns on `GGML_BACKEND_DL` + `GGML_CPU_ALL_VARIANTS`) [15] | Same as llama.cpp | `metal` feature [14] | Yes | Optional `llguidance` feature [14]. You build the tool-call parsing yourself | Embed (in-process) | About 8 MB per arch for libllama + ggml **(estimate from local dylib sizes)** |
| **mistral.rs** | MIT [16] | v0.9.5, 2026-10-19 [73] | Not documented (README names CUDA and Metal, plus MKL/Accelerate wheels) [16] | Not documented | Metal [16] | Yes (2–8 bit) [16] | "Integrated tool calling with grammar enforcement and strict schema mode" [16] | Embed (`mistralrs` crate) or OpenAI server [16] | Not measured |
| **candle** | Apache-2.0 / MIT [17] | Tags 0.11.x [17] | Not documented. Optional MKL on x86 [17] | Not documented | Metal kernels crate [17] | Quantized llama.cpp types [17] | None built in (README does not cover constrained decoding) [17] | Embed. A framework: you write model code and sampling | Not measured |
| **ONNX Runtime via `ort`** | Apache-2.0 [18] | ort 2.0.0-rc.15, 2026-10-19 [73] | ORT 1.32.0 on PyPI has **no macOS x86_64 wheel** (arm64, macOS 14+ only) [19]. sherpa-onnx still ships its own osx-x64 libs (ADR-0005, [25]) | CoreML EP (not evaluated) | Yes | No (ONNX) | None for LLM tool calls | Embed | sherpa-onnx already pulls ORT in |
| **MLX** | MIT [20] | v0.32.5, 2026-11-25 [73] | **No.** Apple silicon only, macOS ≥ 14. "Building for x86_64 on macOS is not supported" [20] | n/a | Yes | Via mlx-lm (not here) | n/a | Python/C++/Swift | n/a |
| **ExecuTorch** | BSD [21] | v1.6.0, 2026-11-12 [73] | Not verified | Not verified | Yes (Arm runs NeuDecide `.pte` on M4 Pro) [30] | No (`.pte`) | No | C++ embed | Not measured |
| **LiteRT-LM** | Apache-2.0 [22] | v0.20.1, 2026-12-03 [73] | CLI runs on "Linux, macOS, Windows"; arch not stated [22] | Not stated | Not stated | No (`.litertlm`) | "Function calling support" [22] | C++/Kotlin/Python stable; Rust **not** in the supported table [22] | Not measured |
| **BaseRT** | Apache-2.0 [23] | Active (pushed 2026-12-04) [23] | **No.** Requires Apple Silicon M1+, macOS 15+ [23] | n/a | Yes | No (`.base` format) [23] | Tool calls in its server [23] | Rust bindings over C API [23] | n/a |

### 1.2 Recommendation and reasoning

**Pick llama.cpp as a `llama-server` sidecar, and keep ADR-0003 as is.**

**Why llama.cpp:**
- It is the only engine in the table that covers all of these at once:
  - AVX-only Intel, with first-class compile-time variants [2].
  - Apple Silicon Metal.
  - GGUF, which is what every candidate tiny model ships: Qwen3, LFM, Granite, Gemma, Moondream2 [9][33][37].
  - Constrained tool calls, logprobs and runtime LoRA [6][7][8].
- It is MIT, so it is compatible with Xenon's license.
- The ggml family is already in the tree via whisper-rs (whisper.cpp).

**Why a sidecar rather than embedding:**
- **Zero new code paths in the agent.** The reflex tier is just another `ProviderProfile` pointing at `http://127.0.0.1:<port>/v1`. `FallbackProvider` and the existing `Provider` trait keep working, and ADR-0003 stays true.
- **Crash isolation.** A ggml abort (or a Metal fault on AMD) kills the sidecar, not the pet. Xenon already has a restart-with-backoff pattern in `mcp.rs` (2 s / 4 s / 8 s, ADR-0008).
- **One engine for every local model.** Router mode (`--models-dir`, `--models-max`) can hold the reflex model and an optional small VLM in one process [6].
- **ADR-0007 friendly.** It does not add a second Cargo `[[bin]]`. A prebuilt helper binary is either a Tauri `externalBin` sidecar (needs `-<target-triple>` filename suffixes [26]) or, simpler, an engine pack downloaded into `~/Library/Application Support/com.xenon.app/engines/`, like the models in `scripts/fetch-models.sh`.
- **What embedding would buy:** roughly 1–5 ms of loopback HTTP per call **(estimate)**. That is noise next to 0.2–1 s of prompt processing [L].

**Build recipe for the engine pack.** Rationale is in [1][2][3][5]; these are recommendations, not yet tested:

- **arm64:**
  ```
  -DGGML_METAL=ON -DGGML_METAL_EMBED_LIBRARY=ON -DGGML_NATIVE=OFF
  ```
  This is upstream's arm64 recipe plus `GGML_NATIVE=OFF`.
- **x86_64 (option A):**
  ```
  -DGGML_NATIVE=OFF -DGGML_AVX=ON -DGGML_F16C=ON -DGGML_AVX2=OFF -DGGML_FMA=OFF -DGGML_METAL=OFF
  ```
  Every Intel Mac that runs macOS 11 (Xenon's floor, ADR-0007) is on Apple's Big Sur list [27]. The oldest CPU on that list is the Mac Pro (Late 2013) Ivy Bridge-EP; the rest are Haswell or newer (inference from the model list). So an AVX + F16C baseline runs on every supported Intel Mac.
- **x86_64 (option B):** `-DBUILD_SHARED_LIBS=ON -DGGML_BACKEND_DL=ON -DGGML_CPU_ALL_VARIANTS=ON`. This adds runtime dispatch, so Haswell+ Macs get the AVX2 path. The cost is several CPU-backend dylibs per pack [2].
- **Do not enable Metal on x86_64 by default.** If it is offered at all, make it an opt-in "experimental GPU", and hand the user off to XeonLLM for GCN cards [76].

**Should the user's existing servers just be used?** Yes, as **T2** (`:8080` Qwen3-14B, `:18140` XeonLLM). The reflex tier needs its own small, always-warm process. A 14B model on this CPU decodes at about 3.8 tok/s **(estimate, scaled by file size from the measured 4B at 13.8 tok/s [L])**, which is far from "reflex".

---

## 2. Tiny models (≤ about 2B)

### 2.1 Model table

BFCL and other benchmark numbers are copied from the model card named. Vendor cards report their own evals; none were reproduced here.

| Model | Params | License (read) | GGUF / ONNX | Tool calling (from card) | Runs in llama-server? | Role fit |
|---|---|---|---|---|---|---|
| **Qwen3-0.6B** | 0.75B (HF safetensors total) [41] | Apache-2.0 [41] | GGUF (local file) [L] | No BFCL on the card. Hermes/Qwen tool format has a native llama.cpp handler [7] | **Yes.** Measured: prompt 188 tok/s, decode 57 tok/s on the Xeon [L] | T1 tool caller, after fine-tuning |
| **Qwen3-1.7B** | 2.03B [41] | Apache-2.0 [41] | GGUF | No BFCL on the card | Yes | T1 (better quality, about 2× slower, estimate) |
| Qwen3-4B | 4.02B [41] | Apache-2.0 [41] | GGUF | — | Yes. Prompt 30 tok/s, decode 14 tok/s on the Xeon [L] | Too slow for T1 on Intel. OK on Apple Silicon |
| Qwen2.5-0.5B-Instruct | 0.49B [42] | Apache-2.0 [42] | GGUF | — | Yes (native Qwen 2.5 handler [7]) | Superseded by Qwen3-0.6B |
| **LFM3-1.7B** | 1.73B; 24 layers (13 conv, 5 sliding-window, 6 global); 256K context [33] | **LFM Open License v1.0** [34] | GGUF and ONNX [33] | **BFCL V4 71.39**, ToolSandbox 80.36. Vendor table: Qwen3.5 4B 55.12, Qwen3.5 9B 62.83 [33] | Needs an "LFM3-compatible" build [33], b11960+ per the VL card [38]. Local Sept build fails [L] | Best T1 candidate if the license is acceptable |
| LFM2.5-350M | 354M [37] | LFM Open License v1.0 [37] | GGUF and ONNX [37] | BFCLv3 44.11, BFCLv4 21.86 [37] | Yes (llama.cpp listed) [37] | Router/classifier, or a T0.5 intent extractor |
| Nexus-TinyFunction-1.2B-v2.0 | 1.17B [39] | Apache-2.0 for the fine-tune, but the **base weights stay under the LFM Open License** [39] | GGUF [39] | Self-reported 85.2% average on 5 BFCL V4 non-live categories (Q8_0, llama-server, RTX 5090); 94.25% simple; irrelevance 80.42% [39] | Yes (it was evaluated via llama-server) [39] | T1 candidate. Tiny publisher (repo created 2026-03) [39] |
| Granite-4.0-H-350M / 4.0-1B | 340M / 1.63B [56] | Apache-2.0 [56] | GGUF [56] | 1B card describes "enhanced tool calling" [56]. LFM's card lists Granite-4.0-H-350M at BFCLv3 43.07 [37] | Yes | Apache-only fallback for T1 |
| Gemma 3 270M / 1B; FunctionGemma 270M | 268M / 1.0B [54] | **Gemma terms**, gated on HF ("manual") [54] | GGUF [54] | LFM card lists Gemma 3 1B at BFCLv3 16.61 [37] | Yes | Weak tool calling. Custom license |
| SmolLM3 | **3.08B** (over 2B) [55] | Apache-2.0 [55] | GGUF [55] | — | Yes | Not tiny |
| Hammer2.1-0.5b / 1.5b | 0.49B / 1.54B [52] | **CC-BY-NC-4.0** [52] | — | — | — | **Excluded (non-commercial)** |
| xLAM-2-1b-fc-r | 1.54B [53] | **CC-BY-NC-4.0** [53] | (3B has GGUF) [53] | — | — | **Excluded (non-commercial)** |
| Arch-Router-1.5B | 1.54B (Qwen2.5-1.5B base) [40] | **Katanemo Community License.** Commercial use needs a separate DigitalOcean license; "Built with DigitalOcean" notice required [40] | GGUF [40] | Router, not a tool caller. Paper claims SOTA preference matching [40] | Yes | **Excluded by license** |
| Supra-Router-51M (used by "Tumnus") | 51.8M [31] | **None declared** [31] | GGUF repo linked [31] | Emits Domain / Complexity / Math / Code / Route; trained on 992 rows [31] | Probably (llama arch) | Not recommended |
| **LFM3-VL-2B** | 2B (card) [38] | LFM Open License v1.0 [38] | GGUF; llama.cpp ≥ b11960 [38] | Tool use and tool search [38] | Yes (b11960+) | Possible small VLM. No GUI-grounding benchmark on the card |
| Moondream2 | 1.93B [46] | Apache-2.0 [46] | GGUF (`ggml-org/moondream2-20250414-GGUF`) and listed in llama.cpp multimodal docs [9] | — | Yes [9] | Small VLM for describing or pointing. Grounding quality unverified |
| Moondream 3 preview | 9.3B total / 2B active MoE [46] | **BSL 1.1** + "No Third-Party Service" grant [46] | Community GGUF only | — | — | Excluded (license, size) |
| Florence-2-base | 0.23B [45] | MIT [45] | No llama.cpp support found in the multimodal docs [9] | — | No (not in [9]) | Would need an ONNX path. Not recommended |
| **LFM3-Audio-2B** | 2B [35] | LFM Open License v1.0 [35] | GGUF (llama.cpp), MLX, ONNX [35] | "Turn spoken requests into tool calls"; ASR, LiveASR (English), TTS, interleaved speech [35] | GGUF listed [35]. Speech output through stock llama-server **not verified** | End-to-end voice (future) |
| LFM2.5-Audio-1.5B | 1.47B (1.2B LM) [36] | LFM Open License v1.0 [36] | GGUF "for CPU inference" [36] | — | Same caveat | English only [36] |
| LFM3-Omni-2B | 2.2B [38b] | LFM Open License [38b] | GGUF [38b] | Any input to text or speech [38b] | Same caveat | Future |
| **Parakeet TDT 0.6B v3** | 0.63B [50] | CC-BY-4.0 [50] | ONNX. **sherpa-onnx int8 package exists** [25] | — | n/a (ASR) | **Intel STT upgrade candidate** via the existing sherpa-onnx dependency |
| **Qwen3-ASR-0.6B** | 0.94B [43] | Apache-2.0 [43] | **sherpa-onnx int8 package exists** (2026-03-25) [25] | 52 languages and dialects [43] | n/a | Multilingual STT candidate |
| Qwen3-TTS-12Hz-0.6B | 0.91B [44] | Apache-2.0 [44] | Community GGUF only | Voice clone [44] | n/a | Heavier than Kokoro |
| Kokoro-82M | 82M [47] | Apache-2.0 [47] | ONNX; in use today [25] | — | n/a | Current TTS. Keep |
| **Pocket-TTS** (Kyutai) | ~100M; "~6x real-time on a CPU of MacBook Air M4"; ~200 ms to first chunk; 2 CPU cores [48] | CC-BY-4.0 [48]. The voice-cloning repo is gated [48] | **sherpa-onnx package exists** [25] | — | n/a | Low-latency TTS candidate |
| Chatterbox | — | MIT [49] | ONNX (turbo) [49] | — | n/a | Not evaluated |
| Silero VAD | — | MIT [51] | In use (ggml format, ADR-0005) | — | n/a | Keep |
| **NeuDecide** | 55.5M (28.7M audio encoder, 11.8M tool encoder, 15.0M decoder) [30] | Apache-2.0 [30]. HF repo gated [30] | ONNX, 43 MB, 3 graphs [30]. Arm ExecuTorch Q4 build is 99.14 MiB [30] | Audio → JSON tool call. Measured by the authors: 46 ms on an M3, 77.6 ms on an M4 Pro (Arm build). English only. ≤ 10 tools recommended [30] | n/a (ORT) | Experimental T0-audio lane |

### 2.2 Picks per role

- **(a) Router / decision:** none at first. Use rules plus self-escalation by the T1 model (§3). If a classifier is wanted later, Apache-2.0 options are Qwen3-0.6B or Granite-4.0-H-350M, prompted or LoRA-tuned to emit `{"route":"reflex|big","needs_vision":bool}` with a JSON-schema grammar. LFM2.5-350M is stronger per its card [37], but carries the LFM license.
- **(b) Tool-calling agent (T1):** Qwen3-0.6B (Apache) as the default, since it is measured fast on the Xeon [L]. Upgrade to LFM3-1.7B [33], or to Qwen3-1.7B plus a LoRA, once evaluated on Xenon's own tool set.
- **(c) Chat:** short small talk can stay on T1. Anything knowledge-heavy goes to T2. LFM3's card itself says to "use retrieval or search for knowledge-heavy tasks" [33].
- **(d) Vision / UI grounding:** keep it on the big VLM (T2). No ≤2B model found here publishes a GUI-grounding benchmark. On the Xeon, image prompt processing for a 2B VLM would take seconds **(estimate from the measured 4B prompt rate of 30 tok/s; images cost hundreds of tokens)**.
- **(e) Audio:**
  - STT: keep whisper. Evaluate Parakeet v3 (English and European languages) or Qwen3-ASR-0.6B through sherpa-onnx [25] as faster Intel options.
  - TTS: keep Kokoro. Try Pocket-TTS [48].
  - End-to-end (LFM3-Audio, NeuDecide) is a later experiment.

---

## 3. Routing and cascade design

### 3.1 What the primary papers say (distilled)

| Approach | Mechanism | Reported result | What Xenon takes from it |
|---|---|---|---|
| FrugalGPT [62] | Cascade: query cheap LLMs first; a learned scorer decides whether to accept or escalate | "match the performance of the best individual LLM (e.g. GPT-4) with up to 98% cost reduction" [62] | Cascade-then-accept with a scorer |
| AutoMix [63] | Small model answers; **few-shot self-verification** estimates reliability; a POMDP router picks a bigger model | "reducing computational cost by over 50% for comparable performance" [63] | Self-verification signal, via an explicit `escalate` tool and a verify step |
| Cascades with Mixture of Thoughts [64] | **Answer consistency** across samples of the weak model is a difficulty signal | — | Optional: 2 samples at T=0.7; disagreement means escalate (costs 2× T1) |
| RouteLLM [60] | Route *before* generation with a router trained on preference data | ">2×" cost reduction "without compromising quality"; transfers across model pairs [60] | Later: train a tiny router on Xenon's own logs |
| Hybrid LLM [65] | Router predicts query difficulty; quality threshold tunable at test time | "up to 40% fewer calls to the large model, with no drop in response quality" [65] | A user-facing "speed ↔ quality" slider maps to the threshold |
| Arch-Router [40] | 1.5B model maps queries to user-defined domain/action policies | SOTA preference matching (abstract) [40] | Policy-as-config idea. Model excluded by license |
| "LMs (Mostly) Know What They Know" [66] | Larger models are reasonably calibrated; P(True) self-evaluation | Calibration improves with scale [66] | **Caveat:** a 0.6B model's logprobs are a weaker confidence signal. Use them only as one input and calibrate |
| Speculative decoding [67] | Draft model proposes tokens; target verifies; output distribution unchanged | Faster exact decoding [67] | For **T2 local** only: `llama-server -md` with a same-tokenizer draft [6], e.g. Qwen3-0.6B drafting for Qwen3-14B. CPU speedup on the Xeon is unmeasured |

### 3.2 Concrete policy Xenon can implement in Rust

```
utterance ─► T0 intent rules ──hit──► execute tool directly ─► speak short ack
              │ miss
              ▼
            T1 reflex (llama-server, tiny model, warm KV prefix)
              │ request: tools=REFLEX_SET ∪ {escalate}, tool_choice="required",
              │          temperature=0, max_tokens=128, logprobs=true, top_logprobs=3
              ▼
          decide(outcome) ──accept──► execute ─► verify (cheap) ──ok──► done
              │ escalate                          │ fail
              ▼                                   ▼
            T2 agent loop (existing Agent::run_utterance with the Agent role chain),
            given the reflex attempt as context ("draft + why escalated")
```

**T0: deterministic intent rules (no model).**
- Use a pure function, `fn match_intent(text) -> Option<ToolCall>`. It can be unit-tested the same way `voice::match_wake` is.
- Patterns:
  - "open X" / "launch X" → `open{name}`
  - "switch to X" → `switch_app`
  - "scroll up/down" → `scroll`
  - "press command tab" → `hotkey`
  - "what app is this" → `frontmost_app`
  - "stop" / "cancel" → abort
  - "remember that …" → `remember`
- Only fire on an exact or near-exact match (Levenshtein with a small budget, as the wake matcher already does). Otherwise fall through to T1.

**T1: reflex request shape.**
- **Tool set:** a deliberately small `REFLEX_SET`: `open`, `switch_app`, `hotkey`, `press_keys`, `scroll`, `wait`, `frontmost_app`, `list_windows`, `remember`, `done`, plus a synthetic `escalate{reason: enum[needs_vision, multi_step, knowledge, unsure, other]}`.
- **Why small:** prefix size drives cold-start cost. 1.5k tokens is about 8 s at 188 tok/s **(estimate)**. llama-server's `cache_prompt` re-evaluates only the unseen suffix [6], so after the first call only the utterance is processed. Keep the system prompt and tool list **byte-stable**.
- **Constraints:** with `--jinja`, tool calls are parsed by llama.cpp's chat handlers [7]. `json_schema` and `grammar` give hard constraints when needed [6].

**`decide()`: escalate if any of these holds.**
- **E1:** the model called `escalate`, or produced plain text instead of a tool call (when `tool_choice=required` is honoured).
- **E2:** the output is unparseable, names an unknown tool, or fails JSON-Schema validation in Rust. One retry is allowed only if the error is cheap to fix; otherwise escalate.
- **E3:** low confidence. Use the minimum token probability over the **tool-name tokens and enum/argument tokens** from `logprobs` [8]. The starting threshold is p_min < 0.5, **to be calibrated** (not evidence-based). See the calibration caveat from [66].
- **E4:** the tool execution returns an error, or the post-action check fails. Examples: `frontmost_app` ≠ the requested app after `open`/`switch_app`, or the screenshot diff/verification fails.
- **E5:** a lexical cue in the user text: "think", "plan", "figure out", "research", "why", "compare", "write"; more than about 25 words; or several clauses joined by "and then".
- **E6:** a vision tool is needed (`click`, `drag`, `look`, `type_text` into an unknown field). These always go to T2, because grounding needs the VLM.
- **E7:** the reflex step count would exceed 2.
- **Never escalate on network-free success.** Speak a short ack from a template, not from the model.

**T2: the big model** is the existing loop. Hand it the reflex attempt ("I tried `open{name:"Safari"}`; it failed with …") so it does not redo work. This is the AutoMix "small answers, verify, escalate" pattern [63].
- Optional **T2-as-judge**: for destructive tools (anything that types or submits), ask T2 to approve the T1 tool call. Approving costs one short completion.

**Logging for calibration.** Keep a local JSONL record per turn with these fields: `{tier, tool, p_min, escalation_reason, user_correction?}`. Write it to the app data dir, opt-in. This gives the data for RouteLLM-style router training later [60]. It never leaves the machine.

### 3.3 Expected latency

**Ivy Bridge Xeon E5-2697 v2, CPU, 12 threads, llama.cpp `3d82ef6`.**

| Model | Prompt tok/s | Decode tok/s | Source |
|---|---|---|---|
| Qwen3-0.6B Q8_0 (604 MiB) | **187.8** | **56.6** | [L] |
| Qwen3-0.6B Q8_0, `-ngl 99` Metal on D700 | 143.2 | **3.6** | [L] |
| Qwen3-4B Q4_K_M (2.32 GiB) | **29.8** | **13.8** | [L] |
| 1.7B Q4_K_M (~1.1 GB) | ~80 | ~30 | **estimate** (interpolated by file size) |
| Qwen3-14B Q4_K_M (8.4 GB, the `:8080` server) | ~8 | ~3.8 | **estimate** (scaled from 4B) |

Per reflex call, with a warm prefix, about 40 new prompt tokens and about 25 output tokens **(all estimates)**:

| Model | Warm call |
|---|---|
| 0.6B | ≈ 0.2 + 0.45 ≈ **0.7 s** |
| 1.7B | ≈ 0.5 + 0.8 ≈ **1.3 s** |
| 4B | ≈ 1.3 + 1.8 ≈ **3.1 s** |

T0 is effectively 0 ms. A T2 escalation to local 14B on this CPU is tens of seconds for a fresh multi-k-token agent prompt **(estimate)**. On this machine, **T2 should prefer a cloud/hub provider or XeonLLM GPU** [76].

**Apple Silicon (no local measurement).** Anchor: llama.cpp's official Apple Silicon table, LLaMA-7B Q4_0 (about 3.6 GB), prompt PP512 / decode TG128 in tok/s [13]:

| Chip | PP512 | TG128 |
|---|---|---|
| M1 (8 GPU cores) | 118 | 14.2 |
| M2 (10) | 180 | 21.9 |
| M3 (10) | 187 | 21.3 |
| M4 (10) | 221 | 24.1 |
| M4 Pro (20) | 440 | 50.7 |
| M4 Max (40) | 886 | 83.1 |

Scaling decode by weight bytes and prompt processing by FLOPs gives these **estimates**:

| Model | M1 decode | M1 prompt | M4 decode | Warm reflex call |
|---|---|---|---|---|
| 0.6B Q8 | 60–85 tok/s | ~1,000+ tok/s | 100–140 tok/s | ≈ **0.25–0.4 s** |
| 1.7B Q4_K_M | 35–45 tok/s | — | 60–75 tok/s | ≈ **0.4–0.7 s** |

Small models carry fixed per-token overhead, so expect the low end.

---

## 4. Provider breadth

| Provider | `/v1/chat/completions` | Tools | Vision | Notes / gaps | Source |
|---|---|---|---|---|---|
| OpenAI | Reference API | Yes | Yes | The spec everyone copies | [77] |
| Ollama | Yes | Yes. **`tool_choice` not supported** | **Base64 only; image URLs not supported** | `response_format` yes; **logprobs no** | [68] |
| LM Studio | Yes (default examples on `localhost:1234/v1`) | Separate docs page (not verified) | "text and images" | Also `/v1/responses` | [69] |
| vLLM | Yes | Needs `--enable-auto-tool-choice` + `--tool-call-parser`; named/required tool choice uses structured outputs | Multimodal chat format | Server-side config matters | [74][75] |
| llama-server / ToshLLM / **XeonLLM** | Yes | `--jinja` | `--mmproj`; URL, base64 or path | logprobs, grammar, LoRA. XeonLLM is the user's **GPL-3.0** llama.cpp fork (an external app, so no license mixing over HTTP) | [6][7][8][76] |
| Anthropic | **OpenAI SDK compat at `https://api.anthropic.com/v1/`** | Yes. **`strict` ignored**; forced `tool_choice` returns 400 on several Claude 5.x models | `image_url` supported | "not … production-ready"; `logprobs` ignored; no prompt caching; system messages hoisted; **Claude 4.7+: temperature < 1 returns 400, and `top_p`+`temperature` together returns 400** | [70] |
| Gemini | **Compat at `https://generativelanguage.googleapis.com/v1beta/openai/`** | Yes | Yes (base64) | "still in beta"; reasoning cannot be disabled on Gemini 3/4 | [71] |
| NVIDIA NIM | Yes | "Supports streaming and tool calling" | Model-dependent | Hosted base `integrate.api.nvidia.com` | [78][79] |
| OpenRouter | Yes (`https://openrouter.ai/api/v1`) | Yes | URL or base64 | `top_logprobs`, `response_format` `json_schema` | [80] |
| OpenCode (Zen / "Console") | `https://opencode.ai/inference/openai/v1/chat/completions` for some models; others natively on `/v1/messages` or `/v1/responses` | — | — | "every text model also works through the other APIs, which Console translates" | [81] |
| 9router | `http://localhost:20128/v1` | — | — | Local Node gateway (MIT); "Format translation (OpenAI ↔ Claude)" | [82] |

**Conclusion.**
- Xenon needs **no** non-OpenAI adapter for basic function. Every row exposes `/v1/chat/completions` with tools.
- Gaps that do matter:
  1. **The Anthropic compat temperature rule** [70]. Make `temperature` per-profile, defaulting to `None`/omitted, or omit it for `api.anthropic.com`. This is a small, separate fix worth filing.
  2. Anthropic compat drops `strict`, `logprobs` and prompt caching [70]. If Claude becomes a heavy T2, a native Messages adapter behind the `Provider` trait pays for itself through prompt caching. That is an optimisation, not a requirement.
  3. Ollama has no `tool_choice` and no logprobs [68]. The reflex tier must therefore not depend on Ollama; use the managed llama-server.
- **LiteLLM is unnecessary.** It is Python (MIT outside `enterprise/`) [61], which conflicts with ADR-0001. 9router already plays the "external gateway" role for users who want one [82].

---

## 5. Fine-tuning a tiny model on Xenon's tool schema

- **Feasibility.** Liquid's docs recommend "500 to 5,000 task examples" and support LoRA, either through Liquid Finetune or as TRL/Unsloth alternatives [83]. LFM3's card lists a GRPO recipe for "Call the right tools in a 108-tool phone app" [33]. Qwen3 is a standard HF causal LM, so any PEFT LoRA flow applies.
- **Data.** Synthesise about 1–3k utterance → tool-call pairs from Xenon's real schemas: `REFLEX_SET` plus `escalate`, with negatives that must call `escalate`. Add the T0 rule paraphrases. Later, add opt-in logged turns (§3.2). Hold out about 10% and measure exact-match tool name and arguments.
- **Training** happens offline, on the developer's machine or a rented GPU. It is Python tooling, not shipped code, so ADR-0001 (app runtime) is unaffected. This is my interpretation of the ADR; confirm it (Q7).
- **Runtime adapter.**
  - `convert_lora_to_gguf.py` turns a PEFT adapter (`adapter_config.json` plus safetensors) into a GGUF adapter. It needs the base config and rejects `embed_tokens`/`lm_head` tensors [10].
  - llama-server loads adapters with `--lora` / `--lora-scaled`, and can select them **per request** via a `lora` field. `--lora-init-without-apply` defers application to `POST /lora-adapters` [6].
  - So the shipped base GGUF stays stock, and Xenon downloads a small adapter (tens of MB, estimate) that can be versioned with the tool schema.
- **Caveat.** Adapters are tied to the exact base model and architecture, so changing the base model means retraining. LFM3 adapters also need an LFM3-capable llama.cpp [33][38].

---

## 6. Risks

| Risk | Detail | Mitigation |
|---|---|---|
| Illegal instruction on Ivy Bridge | Upstream `macos-x64` is built with native defaults on a CI runner [1][3]. `llama-cpp-2` on x86_64 is SSE-only unless target features are passed [15] | Build our own engine pack with an AVX+F16C baseline, or `CPU_ALL_VARIANTS` [2]. Smoke-test on the Mac Pro |
| Metal on AMD | Silent garbage, no fix upstream [11][12]. 3.6 tok/s here [L]. `-ngl 0` may still touch the GPU [5] | `--device none` on x86_64. Metal only on arm64. XeonLLM for GCN users [76] |
| App size | DMG ~65 MB today [L] | Engine pack and models downloaded on enable. About 21 MB per arch measured for the x86_64 llama-server build [L]; a universal pack would be ~40 MB **(estimate)** |
| First-run download | Model 0.4–1.1 GB [L], adapter tens of MB **(estimate)**, engine ~21 MB [L] | Opt-in "Reflex mode" with a progress UI. Reuse the `fetch-models.sh` locations |
| RAM | 0.6B Q8: ~0.6 GB weights [L] + KV. 1.7B Q4_K_M: ~1.1 GB [L] + KV. ADR-0006 already separates idle from active RAM | Small `-c` (e.g. 4096) for the reflex server. Unload after N idle minutes, mirroring the whisper idle unload |
| Licenses | LFM: commercial grant only under $10M revenue; termination on breach [34]. Katanemo, CC-BY-NC, BSL, Gemma terms [40][52][53][46][54]. CC-BY-4.0 needs attribution (Parakeet, Pocket-TTS) [50][48] | Default to Apache-2.0 models. Put LFM behind an explicit user choice. Add model licenses to an About/credits screen |
| Intel speed | 1.7B is about 1.3 s per reflex call (estimate). 4B is about 3 s | Default to 0.6B on x86_64 and 1.7B on arm64 (by `cfg!(target_arch)`, as the whisper default already does) |
| Battery (Apple Silicon laptops) | A warm sidecar idles cheaply, but every utterance now runs T1 first | Skip T1 when on battery and a cloud T2 is configured (setting). T0 still runs |
| Wrong action from a small model | Reflex acts without big-model reasoning | Small `REFLEX_SET` with no typing/submit, verify step (E4), T2-as-judge for destructive tools |
| ONNX Runtime on Intel | Upstream ORT 1.32.0 ships no macOS x86_64 wheel [19] | Stay on sherpa-onnx's bundled ORT for audio. Avoid new direct `ort` dependencies on x86_64 |
| Sidecar lifecycle | Orphaned process, port clash | Bind `127.0.0.1` on a random free port. Kill on quit. `/health` probe. Backoff restarts (mcp.rs pattern) |

---

## 7. Proposed architecture

```
                         ┌─────────────── Xenon (single Rust binary) ────────────────┐
 mic ─► cpal ─► VAD ─► wake (tiny.en) ─► STT (whisper / later sherpa Parakeet) ─┐    │
                                                                                │    │
                                     cascade.rs  ◄──────────────────────────────┘    │
                                     ├─ T0 match_intent()  ──► tools.rs (direct)     │
                                     ├─ T1 reflex provider ──► HTTP 127.0.0.1:P/v1 ──┼──► llama-server sidecar
                                     │     decide(outcome)                           │    (engine pack; tiny GGUF,
                                     └─ T2 Agent::run_utterance (Agent role chain) ──┼──►  warm prefix, --device none on x86)
                                                                                     │
                                     FallbackProvider ─► :8080 / :18140 / cloud ─────┼──► T2 providers
                                     tts.rs (Kokoro / Pocket-TTS via sherpa-onnx) ◄──┘
                         └────────────────────────────────────────────────────────────┘
```

Where each piece plugs in:

- **`config.rs`:**
  - Add `AgentRoles.reflex: String`. Empty means the reflex tier is off.
  - Add `ReflexConfig { enabled, engine_dir, model_path, lora_path, ctx: u32, threads, p_min: f32, max_steps: u8, on_battery: Skip|Run }`.
  - Pick defaults by `cfg!(target_arch)`, as `default_whisper_model_path` already does.
- **New `engine.rs` (sidecar supervisor):**
  - Spawn with `std::process::Command` (or the Tauri shell plugin's `sidecar()` [26]).
  - Args: `-m <gguf> [--lora <gguf>] -c 4096 --host 127.0.0.1 --port <free> --jinja` plus `--device none` on x86_64.
  - Poll `/health`, restart with 2/4/8 s backoff, and kill on drop and quit. This mirrors `mcp.rs::StdioConn`.
  - Register an internal `ProviderProfile` named "Reflex (local)".
- **`provider.rs`:**
  - Add optional `tool_choice`, `response_format`, `logprobs`/`top_logprobs`, `parallel_tool_calls` and a per-request `lora` field. Serialize them with `skip_serializing_if = Option::is_none` so strict servers are unaffected.
  - Parse `choices[].logprobs.content[]` into `ChatChunk.logprobs: Vec<(String, f32)>`.
  - Make `temperature` omittable per profile (fixes Anthropic 4.7+ [70]).
  - The `Provider` trait itself is unchanged, so ADR-0003 holds.
- **New `cascade.rs`:**
  - `match_intent()` (T0, pure).
  - `reflex_request()` (builds the `REFLEX_SET` schema with a byte-stable prefix).
  - `decide(&ReflexOutcome, &Policy) -> Decision` (pure, table-tested).
  - `verify()` (cheap post-checks via `frontmost_app` / `list_windows`).
- **`agent.rs`:** `run_utterance` becomes `cascade::handle(text)`. It calls T0, then T1, and falls back to the current loop with an optional "reflex draft" message. `Agent::with_roles` gains the reflex provider.
- **`voice.rs` / `runtime.rs`:**
  - No change to wake matching.
  - Optional later: for very short commands, try T0 on the **tiny.en wake transcript** before loading the main STT model. That would skip a main-STT pass for "open Safari". Untested idea.
- **`tools.rs`:** add a synthetic `escalate` tool, used only by T1 and never executed. Tag tools with `reflex_safe: bool`.
- **ADR:** add a short ADR-0009, "Reflex tier: managed llama-server sidecar, HTTP-only". It extends ADR-0003 rather than reversing its "native llama-cpp-rs deferred" decision.

---

## 8. Claims from the friend's write-up: verified / refuted / unverifiable

| Claim | Verdict | Evidence |
|---|---|---|
| NeuDecide: 43 MB, audio → tool call | **Verified.** 43 MB ONNX, 55.5M params, Apache-2.0, English, ≤10 tools; HF repo gated | [30] |
| Tumnus: 51M router | **Verified, with caveats.** Go plugin for the Bifrost gateway, Apache-2.0. Uses `SupraLabs/Supra-Router-51M` (51.8M params), which declares **no license** and was trained on 992 rows | [31] |
| PhoneLLM Mini: 30B MoE / 3.5B active | **Verified, but not "tiny".** Fine-tune of Nemotron 3 Nano 30B-A3B ("3.5B active … 30B total"). BSD-2 plus the NVIDIA Nemotron Open Model License. vLLM/B200 recipe | [32] |
| LFM3-Audio-2B | **Verified.** 2B, ASR/TTS/tool calls, GGUF; LFM Open License | [35] |
| LFM2.5-Audio-1.5B | **Verified.** 1.47B, English, GGUF; LFM license | [36] |
| LFM2 / LFM2.5-350M | **Verified** (LFM2.5-350M; LFM2-350M appears in its comparison table) | [37] |
| Nexus-TinyFunction-1.2B-v2.0 | **Verified.** Self-reported BFCL V4 subset 85.2%; base under LFM license | [39] |
| Arch-Router-1.5B (katanemo) | **Verified, license-restricted** (commercial needs a separate license) | [40] |
| Qwen2.5-0.5B, Qwen3-0.6B / 1.7B / 4B | **Verified**, Apache-2.0. 0.6B and 4B measured locally | [41][42][L] |
| Qwen3-ASR | **Verified.** 0.6B/1.7B, Apache; sherpa-onnx int8 package | [43][25] |
| Qwen3-TTS | **Verified.** 0.6B/1.7B, Apache | [44] |
| Florence-2 | **Verified**, MIT, 0.23B. No llama.cpp path found | [45][9] |
| Moondream2 / 3 | **Verified.** md2 Apache-2.0 with llama.cpp support; md3 BSL-1.1, 9B/2B-active | [46][9] |
| Kokoro-82M | **Verified**, Apache-2.0, already in use | [47] |
| Pocket-TTS (Kyutai) | **Verified.** ~100M, CPU, CC-BY-4.0; sherpa-onnx package | [48][25] |
| Chatterbox | **Verified**, MIT | [49] |
| Parakeet TDT v3 | **Verified.** 0.6B, CC-BY-4.0; sherpa-onnx int8 package | [50][25] |
| Silero VAD | **Verified**, MIT, already in use | [51] |
| Hammer / xLAM small function callers | **Verified, but CC-BY-NC-4.0** (non-commercial) | [52][53] |
| Gemma 3 270M / 1B | **Verified.** Gemma terms, gated | [54] |
| SmolLM3 | **Verified**, but 3B (above the ≤2B scope) | [55] |
| Granite 4 nano | **Verified.** 350M/1B, Apache-2.0 | [56] |
| BaseRT | **Verified.** Apple Silicon/GB10/Strix only. **Not usable on Intel Macs** | [23] |
| BigMoeOnEdge | **Verified.** Apache-2.0, llama.cpp-based; streams MoE experts from flash. Irrelevant to a ≤2B reflex tier | [24] |
| AuraRouter | **Verified.** MIT, **Python** (MCP router; local first, Gemini fallback). Conflicts with ADR-0001 as a dependency | [57] |
| ClawXRouter | **Verified exists.** OpenBMB, TypeScript. README badge says MIT but the repo root has no LICENSE file; last push 2026-03-31 | [58] |
| Sriti Core | **Verified exists.** Python cascade proxy; license NOASSERTION; 13 stars | [59] |
| RouteLLM (lm-sys) | **Verified.** Apache-2.0, Python; last push 2024-08-10. The paper is useful; the code is not usable in Xenon | [60] |
| LiteLLM | **Verified.** MIT (except `enterprise/`), **Python**; not needed | [61] |
| "Ivy Bridge has no F16C" (from the task brief) | **Refuted.** `sysctl machdep.cpu.features` lists F16C, and ggml's `ivybridge` variant is AVX+F16C | [L][2] |

No candidate turned out to be fabricated. Several are unsuitable on license or platform grounds.

---

## 9. Open questions for the user

1. **License policy:** are LFM Open License models acceptable (free below $10M annual revenue; terminates on breach [34])? Or should Xenon default to Apache-2.0 only (Qwen3 / Granite)?
2. **Engine distribution:** bundle llama-server in the DMG (~+21 MB per arch measured, ~40 MB universal estimated)? Or download an "engine pack" when Reflex mode is first enabled (recommended)? Or rely only on the user's own servers?
3. **Reflex authority:** may T1 act alone on anything that types, submits or deletes? Or must those always go to T2, or a T2 judge?
4. **Latency target:** what end-of-speech → action budget defines "reflex" (e.g. < 1 s on the Mac Pro)? That decides 0.6B vs 1.7B on Intel.
5. **XeonLLM:** should Xenon detect XeonLLM and recommend it as the T2 GPU path on GCN Macs? It is GPL-3.0, so it must stay a separate app; Xenon must never bundle it.
6. **Telemetry:** OK to keep an opt-in local JSONL of routing decisions for threshold calibration and a later learned router?
7. **ADR-0001 scope:** does "no Python" cover only the shipped app, so that offline LoRA training in Python is acceptable?
8. **Local llama.cpp:** upgrade `~/llama.cpp` beyond b11960 so LFM3 models load? Today the build fails on `lfm3` [L].
9. **STT on Intel:** try Parakeet v3 or Qwen3-ASR through sherpa-onnx (already linked) in place of whisper `base.en`?
10. **Default T2 on the Mac Pro:** the local Qwen3-14B on CPU (~3.8 tok/s estimated), XeonLLM on the D700s, or a cloud profile?
11. **Anthropic temperature bug:** should the per-profile `temperature` fix (§4) be filed as its own issue now?

---

## Appendix A: local measurements ([L])

All run on 2026-12-04 on the developer machine. Read-only commands; nothing installed.

- `sysctl -n machdep.cpu.brand_string machdep.cpu.features` → `Intel(R) Xeon(R) CPU E5-2697 v2 @ 2.70GHz` with `… SSE4.1 SSE4.2 … AVX1.0 RDRAND F16C`. No AVX2/FMA (leaf7: `RDWRFSGS SMEP ERMS …`).
- `system_profiler SPDisplaysDataType` → 2× AMD FirePro D700, 6 GB, Metal 2.
- `rustc --print cfg --target x86_64-apple-darwin` → target features `cmpxchg16b fxsr sse sse2 sse3 sse4.1 ssse3` (no AVX), rustc 1.99.1.
- `~/llama.cpp/build-metal/CMakeCache.txt` → `GGML_NATIVE=ON`, `GGML_METAL=ON`, commit `3d82ef6` (2026-09-20).
- `llama-bench -ngl 0 -t 12 -p 256 -n 32 -r 2`:

  | Model | pp256 tok/s | tg32 tok/s |
  |---|---|---|
  | qwen3 0.6B Q8_0 | 187.82 ± 0.36 | 56.64 ± 2.65 |
  | qwen3 4B Q4_K_M | 29.81 ± 0.35 | 13.83 ± 0.07 |

  The `:8080` server was resident but idle during the runs.
- `llama-bench -ngl 99` on qwen3 0.6B Q8_0 (Metal, D700, `simdgroup matrix mul = false`): pp256 143.16 tok/s, tg32 3.62 tok/s. Output correctness was not checked.
- `llama-completion -m coder-lfm3-1.7b-…Q4_K_M.gguf` → `unknown model architecture: 'lfm3'`.
- Sizes:
  - `llama-server` + unique dylibs (x86_64, Metal on): ≈ 21.1 MB.
  - `/Applications/Xenon.app`: 65 MB.
  - Qwen3-0.6B-Q8_0.gguf: 639 MB. Qwen3-4B-Q4_K_M: 2.50 GB. Qwen3-14B-Q4_K_M: 9.0 GB. LFM3 1.7B Q4_K_M: 1.10 GB.

---

## Sources

Engines and build
- [1] ggml CMake options (GGML_NATIVE default, AVX/AVX2/FMA/F16C, METAL default, BACKEND_DL, CPU_ALL_VARIANTS): https://github.com/ggml-org/llama.cpp/blob/master/ggml/CMakeLists.txt
- [2] ggml CPU backend variants (`sandybridge` SSE42+AVX; `ivybridge` SSE42+AVX+F16C; `haswell` first with AVX2): https://github.com/ggml-org/llama.cpp/blob/master/ggml/src/CMakeLists.txt
- [3] llama.cpp release workflow (macos-x64 on `macos-15-intel`, `-DGGML_METAL=OFF`, no GGML_NATIVE override): https://github.com/ggml-org/llama.cpp/blob/master/.github/workflows/release.yml
- [4] llama.cpp releases (v1.1.1 / b12977, 2026-12-04; macos-arm64 and macos-x64 assets): https://github.com/ggml-org/llama.cpp/releases
- [5] llama.cpp build docs (Metal default on macOS; `-ngl 0`; `--device none`; GGML_NATIVE; GGML_BACKEND_DL): https://github.com/ggml-org/llama.cpp/blob/master/docs/build.md
- [6] llama-server README (`--jinja`, `response_format`/`json_schema`, `grammar`, `--lora`/`--lora-scaled`/per-request `lora`/`--lora-init-without-apply`, `--mmproj`, `-md` draft, `--models-dir` router mode, `cache_prompt`, `--device`): https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md
- [7] llama.cpp function calling (native/generic handlers; `--jinja`; parallel tool calls): https://github.com/ggml-org/llama.cpp/blob/master/docs/function-calling.md
- [8] llama-server `logprobs`/`top_logprobs` handling in OAI chat: https://github.com/ggml-org/llama.cpp/blob/master/tools/server/server-common.cpp
- [9] llama.cpp multimodal docs (Moondream2, SmolVLM, Qwen2.5-VL, Gemma 3; audio models): https://github.com/ggml-org/llama.cpp/blob/master/docs/multimodal.md
- [10] convert_lora_to_gguf.py: https://github.com/ggml-org/llama.cpp/blob/master/convert_lora_to_gguf.py
- [11] Issue #30702, Metal silently corrupts output on Intel Mac + AMD GPU (closed stale 2026-12-01): https://github.com/ggml-org/llama.cpp/issues/30702
- [12] Issue #19563, Metal garbage on AMD discrete GPUs (closed stale; PR #19567 not merged): https://github.com/ggml-org/llama.cpp/issues/19563
- [13] llama.cpp Apple Silicon performance discussion #4167: https://github.com/ggml-org/llama.cpp/discussions/4167
- [14] llama-cpp-2 on docs.rs (0.1.161, 2026-11-03) and features: https://docs.rs/crate/llama-cpp-2/latest, https://docs.rs/crate/llama-cpp-2/latest/features
- [15] llama-cpp-rs repo and `llama-cpp-sys-2/build.rs` (GGML_NATIVE / target_feature mapping, dynamic-backends): https://github.com/utilityai/llama-cpp-rs, https://github.com/utilityai/llama-cpp-rs/blob/main/llama-cpp-sys-2/build.rs
- [16] mistral.rs README: https://github.com/EricLBuehler/mistral.rs
- [17] candle README and Cargo manifests: https://github.com/huggingface/candle
- [18] ort releases (v2.0.0-rc.15): https://github.com/pykeio/ort/releases
- [19] onnxruntime on PyPI (1.32.0, 2026-11-13; macOS wheels arm64 only): https://pypi.org/project/onnxruntime/
- [20] MLX install docs (Apple silicon, macOS ≥ 14, no x86_64 build) and repo: https://ml-explore.github.io/mlx/build/html/install.html, https://github.com/ml-explore/mlx
- [21] ExecuTorch (BSD license): https://github.com/pytorch/executorch, https://github.com/pytorch/executorch/blob/main/LICENSE
- [22] LiteRT-LM README: https://github.com/google-ai-edge/LiteRT-LM
- [23] BaseRT README (requirements, bindings, license): https://github.com/basecompute/baseRT
- [24] BigMoeOnEdge README: https://github.com/Helldez/BigMoeOnEdge
- [25] sherpa-onnx model releases (ASR: `sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8`, `sherpa-onnx-qwen3-asr-0.6B-int8-2026-03-25`, silero_vad; TTS: kokoro, `sherpa-onnx-pocket-tts-2026-01-26`): https://github.com/k2-fsa/sherpa-onnx/releases/tag/asr-models, https://github.com/k2-fsa/sherpa-onnx/releases/tag/tts-models
- [26] Tauri v2 sidecar docs: https://v2.tauri.app/develop/sidecar/
- [27] Apple: macOS Big Sur compatible computers: https://support.apple.com/en-euro/103111

Models
- [30] NeuDecide: https://github.com/neuphonic/neudecide, https://huggingface.co/neuphonic/neudecide, https://huggingface.co/Arm/neudecide-int4-executorch
- [31] Tumnus and Supra-Router-51M: https://github.com/SpaceshipCreative/tumnus-router, https://huggingface.co/SupraLabs/Supra-Router-51M
- [32] PhoneLLM Mini Alpha 2 and Nemotron 3 Nano: https://huggingface.co/pipecat-ai/phonellm-mini-alpha-2, https://huggingface.co/nvidia/NVIDIA-Nemotron-3-Nano-30B-A3B-BF16
- [33] LFM3-1.7B card and GGUF: https://huggingface.co/LiquidAI/LFM3-1.7B, https://huggingface.co/LiquidAI/LFM3-1.7B-GGUF
- [34] LFM Open License v1.0 text: https://huggingface.co/LiquidAI/LFM3-1.7B/blob/main/LICENSE
- [35] LFM3-Audio-2B: https://huggingface.co/LiquidAI/LFM3-Audio-2B
- [36] LFM2.5-Audio-1.5B: https://huggingface.co/LiquidAI/LFM2.5-Audio-1.5B
- [37] LFM2.5-350M (benchmarks incl. Granite/Gemma/Qwen3.5 comparison): https://huggingface.co/LiquidAI/LFM2.5-350M
- [38] LFM3-VL-2B (llama.cpp ≥ b11960): https://huggingface.co/LiquidAI/LFM3-VL-2B ; [38b] LFM3-Omni-2B: https://huggingface.co/LiquidAI/LFM3-Omni-2B
- [39] Nexus-TinyFunction-1.2B-v2.0: https://huggingface.co/nexus-syntegra/Nexus-TinyFunction-1.2B-v2.0
- [40] Arch-Router-1.5B card, license, paper: https://huggingface.co/katanemo/Arch-Router-1.5B, https://huggingface.co/katanemo/Arch-Router-1.5B/blob/main/LICENSE, https://arxiv.org/abs/2506.16655
- [41] Qwen3: https://huggingface.co/Qwen/Qwen3-0.6B, https://huggingface.co/Qwen/Qwen3-1.7B, https://huggingface.co/Qwen/Qwen3-4B
- [42] Qwen2.5-0.5B-Instruct: https://huggingface.co/Qwen/Qwen2.5-0.5B-Instruct
- [43] Qwen3-ASR-0.6B: https://huggingface.co/Qwen/Qwen3-ASR-0.6B
- [44] Qwen3-TTS-12Hz-0.6B-Base: https://huggingface.co/Qwen/Qwen3-TTS-12Hz-0.6B-Base
- [45] Florence-2-base: https://huggingface.co/microsoft/Florence-2-base
- [46] Moondream2 and Moondream 3 preview: https://huggingface.co/vikhyatk/moondream2, https://huggingface.co/moondream/moondream3-preview
- [47] Kokoro-82M: https://huggingface.co/hexgrad/Kokoro-82M
- [48] Pocket-TTS: https://huggingface.co/kyutai/pocket-tts-without-voice-cloning, https://huggingface.co/kyutai/pocket-tts
- [49] Chatterbox: https://huggingface.co/ResembleAI/chatterbox, https://huggingface.co/ResembleAI/chatterbox-turbo-ONNX
- [50] Parakeet TDT 0.6B v3: https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3
- [51] Silero VAD: https://github.com/snakers4/silero-vad
- [52] Hammer2.1: https://huggingface.co/MadeAgents/Hammer2.1-0.5b, https://huggingface.co/MadeAgents/Hammer2.1-1.5b
- [53] xLAM-2: https://huggingface.co/Salesforce/xLAM-2-1b-fc-r, https://huggingface.co/Salesforce/xLAM-2-3b-fc-r-gguf
- [54] Gemma 3 / FunctionGemma: https://huggingface.co/google/gemma-3-270m-it, https://huggingface.co/google/gemma-3-1b-it, https://huggingface.co/google/functiongemma-270m-it
- [55] SmolLM3-3B: https://huggingface.co/HuggingFaceTB/SmolLM3-3B
- [56] Granite 4.0 nano: https://huggingface.co/ibm-granite/granite-4.0-h-350m, https://huggingface.co/ibm-granite/granite-4.0-1b

Routers and gateways
- [57] AuraRouter: https://github.com/AuraCoreDynamics/aurarouter
- [58] ClawXRouter: https://github.com/OpenBMB/ClawXRouter
- [59] Sriti Core: https://github.com/sriti-ai/sriti-core
- [60] RouteLLM paper and repo: https://arxiv.org/abs/2406.18665, https://github.com/lm-sys/RouteLLM
- [61] LiteLLM (LICENSE): https://github.com/BerriAI/litellm/blob/main/LICENSE

Papers
- [62] FrugalGPT: https://arxiv.org/abs/2305.05176
- [63] AutoMix: https://arxiv.org/abs/2310.12963
- [64] LLM Cascades with Mixture of Thoughts: https://arxiv.org/abs/2310.03094
- [65] Hybrid LLM: https://arxiv.org/abs/2404.14618
- [66] Language Models (Mostly) Know What They Know: https://arxiv.org/abs/2207.05221
- [67] Speculative decoding: https://arxiv.org/abs/2211.17192

Providers
- [68] Ollama OpenAI compatibility: https://docs.ollama.com/api/openai-compatibility
- [69] LM Studio OpenAI compatibility: https://lmstudio.ai/docs/developer/openai-compat
- [70] Anthropic (Claude) OpenAI SDK compatibility: https://platform.claude.com/docs/en/api/openai-sdk
- [71] Gemini OpenAI compatibility: https://aistudio.google.com/docs/openai
- [72] llama.cpp license (MIT): https://github.com/ggml-org/llama.cpp/blob/master/LICENSE
- [73] Release dates via GitHub releases: https://github.com/EricLBuehler/mistral.rs/releases, https://github.com/pykeio/ort/releases, https://github.com/ml-explore/mlx/releases, https://github.com/pytorch/executorch/releases, https://github.com/google-ai-edge/LiteRT-LM/releases
- [74] vLLM online serving: https://docs.vllm.ai/en/latest/serving/online_serving/
- [75] vLLM tool calling: https://docs.vllm.ai/en/latest/features/tool_calling/
- [76] XeonLLM README (GPL-3.0; AMD GCN Metal patches; Mac Pro 6,1 measurements): https://github.com/SamerKharboush/xeonllm
- [77] OpenAI Chat Completions API reference: https://platform.openai.com/docs/api-reference/chat
- [78] NVIDIA NIM LLM API reference: https://docs.api.nvidia.com/nim/reference/llm-apis
- [79] NVIDIA NIM function calling: https://docs.nvidia.com/nim/large-language-models/latest/function-calling.html
- [80] OpenRouter API overview: https://openrouter.ai/docs/api/reference/overview
- [81] OpenCode Zen / Console docs: https://opencode.ai/docs/zen/
- [82] 9router: https://github.com/decolua/9router
- [83] Liquid AI fine-tuning docs: https://docs.liquid.ai/lfm/fine-tuning

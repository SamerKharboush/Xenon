# Spec: Reflex cascade — tiny local brain, big model only when needed

Status: ready for implementation · Date: 2026-12-04
Research: [docs/research/2026-12-tiny-local-cascade.md](../research/2026-12-tiny-local-cascade.md) (numbers and sources live there; `[L]` = measured on the Mac Pro).
ADR: [0009-reflex-cascade-sidecar.md](../adr/0009-reflex-cascade-sidecar.md)

## 1. Problem

Every Xenon utterance today goes to the configured Agent/Chat provider, usually a large remote or local model. Simple commands ("open Safari", "scroll down", "switch to Mail") wait for a big model, cost API calls, and fail when the network or provider does. We want Xenon to feel instant and work offline for routine commands, while keeping the big model for hard work — without growing the app or adding Python.

## 2. Goals / non-goals

Goals
- G1 Routine commands act **< 1 s** from end of speech on the Mac Pro (Xeon E5-2697 v2, no AVX2) and faster on Apple Silicon.
- G2 The big model is called only on escalation; escalations are visible and capped.
- G3 DMG stays ≈ 65 MB; engine + models are an opt-in download.
- G4 Works with no API keys and no network for routine commands.
- G5 Any OpenAI-compatible provider (9router, OpenAI, Anthropic compat, Gemini compat, NIM, OpenRouter, Ollama, LM Studio, vLLM, XeonLLM, OpenCode) can be the escalation "thinker".

Non-goals (this spec)
- Embedding an inference engine in the Xenon binary (rejected, ADR-0009).
- End-to-end speech models (LFM3-Audio, NeuDecide) — later experiment.
- Local GUI grounding with a tiny VLM — vision stays on the big VLM.
- LoRA fine-tuning — later phase; this spec only collects opt-in data for it.
- LiteLLM or any Python in the shipped app (ADR-0001).

## 3. Decisions (from the grilling session, 2026-12-04)

| # | Decision |
|---|---|
| D1 | Tune for both CPUs: detect at runtime; Apple Silicon gets larger/GPU defaults, Intel-no-AVX2 gets the smallest fast model and escalates more. |
| D2 | Engine = **managed `llama-server` sidecar** (llama.cpp, MIT), spoken to over the existing OpenAI-compatible provider. ADR-0003 stays. |
| D3 | Escalation is **automatic** to the user-chosen thinker provider, with a daily cap and a visible "escalated" badge. |
| D4 | Engine + model are **downloaded on first enable** ("Fast local brain" pack), CPU-matched; nothing bundled in the DMG. |
| D5 | Audio keeps the STT→agent→TTS pipeline; make it faster (sherpa-onnx models, streaming), plus Tier 0 rules. |
| D6 | Fine-tuning later; ship opt-in, local-only routing logs now. |
| D7 | Default reflex model **LFM3-1.7B** (LFM Open License v1.0 shown and accepted at download; free < $10M revenue). Apache-2.0 **Qwen3-0.6B / 1.7B** offered as alternatives and as the automatic fallback when LFM3 misses the latency gate (§7). |
| D8 | The reflex model **may** run typing/submitting/deleting tools itself; the existing confirmation / `allow_scripts` gates still apply. |
| D9 | Reflex latency target **< 1 s** (p50, warm). |
| D10 | No default thinker: onboarding/Settings asks the user to pick one; until picked, escalation uses the existing Agent role chain. |

## 4. Architecture

```
utterance (voice STT or text)
  └─► T0 intent rules (intent.rs, no model, ~0 ms)
        ├─ hit ─► execute tool ─► templated ack
        └─ miss
  └─► T1 reflex (reflex.rs → OpenAICompatProvider → managed llama-server on 127.0.0.1)
        request: tools = REFLEX_SET ∪ {escalate}, tool_choice = "required",
                 temperature 0, max_tokens 128, logprobs + top_logprobs 3,
                 byte-stable system prompt + tool list (prefix cache)
        decide(): accept ─► execute ─► cheap verify ─► ok ─► done
                  escalate (E1–E8) ─┐
  └─► T2 thinker (existing Agent::run_utterance with the Thinker role chain),
        given "reflex tried X, escalated because Y" as context
```

### 4.1 Tier 0 — intent rules (`src-tauri/src/intent.rs`)
Pure `fn match_intent(text: &str, cfg) -> Option<ToolCall>`; fuzzy matching like `voice::match_wake`. Covers open/launch X, switch to X, scroll up/down, press <hotkey>, what app is this, stop/cancel, remember that …. Exact/near-exact only; otherwise fall through. Rules table is data, unit-tested.

### 4.2 Engine manager (`src-tauri/src/engine.rs`)
- **CPU profile** at startup: `arm64` → `apple`; `x86_64` + AVX2 → `x86-avx2`; `x86_64` without AVX2 → `x86-avx` (Ivy Bridge). Exposed in `xenon --permissions`-style `xenon --engine-info`.
- **Engine pack**: our own llama.cpp build, published as assets on Xenon's GitHub release (`xenon-engine-<llama-build>-<arch>.tar.gz` + `.sha256`). arm64: Metal on. x86_64: `GGML_NATIVE=OFF GGML_BACKEND_DL=ON GGML_CPU_ALL_VARIANTS=ON` (runtime dispatch incl. `ivybridge`), Metal **off** (AMD Metal produces garbage upstream; measured 3.6 vs 56.6 tok/s). Must be ≥ b11960 (LFM3 support). Installed to `~/Library/Application Support/xenon/engines/<build>/`, SHA-256 verified, quarantine stripped, ad-hoc signed by CI.
- **Model pack**: GGUF from the vendor's Hugging Face repo, pinned URL + SHA-256 in a manifest (`src-tauri/assets/pack-manifest.json`, kind=reflex components), into `…/xenon/models/reflex/`. Resumable download with progress, like the updater.
- **Supervisor**: spawn `llama-server -m <gguf> -c 4096 --host 127.0.0.1 --port <free> --jinja --cache-prompt` (+ `--device none -t <physical cores>` on x86_64); health-check `/health`; restart with backoff; kill on quit; never touch other llama-servers (8080/18140). After start, send one warm-up request with the exact reflex prefix.
- Registered as a hidden provider profile `reflex-local` so all calls go through `OpenAICompatProvider` (ADR-0003).

### 4.3 Provider plumbing (`provider.rs`, `config.rs`)
- `ChatRequest` gains optional `tool_choice`, `response_format`, `logprobs`, `top_logprobs`; response surfaces per-token logprobs when present.
- **`temperature` becomes optional per profile** (default: omit for `api.anthropic.com`; Claude 4.7+ rejects < 1 via the compat layer). Fixes `agent.rs:344/371`, `grounding.rs:44`.
- New role **`thinker`** in `AgentRoles` (falls back to `agent` when empty).

### 4.4 Reflex tier (`src-tauri/src/reflex.rs`)
- `REFLEX_SET` = `open, switch_app, hotkey, press_keys, type_text (focused field only), scroll, wait, frontmost_app, list_windows, remember, done` + synthetic `escalate{reason: needs_vision|multi_step|knowledge|unsure|other}`. Web tools and MCP are T2-only.
- `decide()` escalates when:
  - E1 model called `escalate` or answered in prose;
  - E2 unparseable / unknown tool / JSON-schema invalid (one cheap retry max);
  - E3 min probability over tool-name + enum/arg tokens < `reflex_confidence` (default 0.5, calibrated later; ignored if the server returns no logprobs);
  - E4 tool error or failed cheap verification (e.g. `frontmost_app` ≠ requested after open/switch);
  - E5 lexical cue (think, plan, research, why, compare, write…), > 25 words, or chained clauses;
  - E6 needs vision (`click`, `drag`, `look`, typing into an unknown field);
  - E7 more than 2 reflex steps;
  - E8 intent/tool mismatch — the utterance lacks a cue matching the chosen tool (e.g. `type_text` for "open Safari", `press_keys` without a key/modifier word, `open` without open/launch/start/run/show, `switch_app` without switch/go to/bring up/focus, `scroll` without a scroll cue, `remember` without remember/note/don't forget). Prevents the tiny model typing into the focused field.
- Confirmation gates (D8) run exactly as in the agent loop.
- Hand-off to T2 includes the reflex attempt and reason so T2 does not redo it.

### 4.5 Escalation budget & UX
- Settings → **Reflex** section: enable toggle, model picker (LFM3-1.7B default, Qwen3-0.6B, Qwen3-1.7B; licence shown), thinker profile picker, daily escalation cap (default 200, 0 = unlimited), speed↔quality slider (maps to `reflex_confidence` and E5 sensitivity), download/remove pack, status (engine running, port, tok/s from last warm-up).
- Pet bubble/tray shows a small **"↑ thinker"** badge on escalated turns; when the cap is hit, Xenon says so and stays on T1 (or asks once to continue).
- Onboarding step "Fast local brain": shows CPU profile, pack size (~25 MB engine + ~1.1 GB model), licence, Download / Skip.

### 4.6 Routing log (opt-in, local only)
`~/Library/Application Support/xenon/logs/reflex.jsonl`, one line per turn: `{ts, tier, tool, p_min, escalation_reason, latency_ms, user_correction}` — no transcript text unless `reflex_log_text` is on. `xenon --reflex-stats` prints tier hit rates, p50/p95 latency, escalation reasons. Rotated at 10 MB.

### 4.7 Audio speedups
- Evaluate sherpa-onnx **Parakeet TDT 0.6B v3 int8** and **Qwen3-ASR-0.6B int8** vs whisper `base.en` on the Mac Pro (WER on a fixed clip set + latency); switch the Intel default if better on both.
- TTS: start speaking the first sentence while the rest is generated (sentence-chunked streaming); evaluate Pocket-TTS vs Kokoro.
- Confirm sherpa-onnx's bundled ONNX Runtime still has an x86_64 macOS build before switching anything (upstream ORT dropped macOS x86_64 wheels).

## 5. Performance budgets (acceptance)

Measured on the Mac Pro (x86-avx, engine b12977) 2026-12-05 — see
[docs/stress-report.md](../stress-report.md) "Reflex tier". PASS/FAIL is per the
best model (LFM3-1.7B) unless noted.

| Metric | Mac Pro (x86-avx) | Measured (Mac Pro) | Apple Silicon M1+ |
|---|---|---|---|
| T0 decision | < 5 ms | **PASS** — 0.02 ms p50 | < 5 ms |
| T1 warm call (end of STT → tool call parsed) p50 | < 1.0 s | **PASS** — LFM3-1.7B 668 ms (Qwen3-0.6B 636 ms; Qwen3-1.7B 2034 ms FAIL) | < 0.5 s |
| Engine cold start to ready (incl. warm-up) | < 15 s, off the UI thread | **PASS** — 1.3–1.5 s to `/health` (warm-up call 3.6–9.0 s) | < 5 s |
| Reflex RAM (engine + model) | < 2 GB | **PASS** — LFM3-1.7B 1513 MB, Qwen3-0.6B 1488 MB (Qwen3-1.7B 2002 MB FAIL) | < 2 GB |
| Idle Xenon RAM with reflex disabled | unchanged vs v0.3.5 | unchanged (engine is opt-in, not loaded) | unchanged |
| DMG size | ≤ 70 MB | unchanged — engine + model are an opt-in download | ≤ 70 MB |

Note: the T1 p50 budget is met, but Qwen3-0.6B's p95 is 7817 ms (prose-retry
blowup on knowledge/vision turns) while LFM3-1.7B's p95 is 735 ms — the reason
§7 pre-selects LFM3-1.7B on `x86-avx`.

## 6. Testing
- Unit: `match_intent` table; `decide()` with synthetic responses for E1–E8; CPU-profile detection (mock sysctl); manifest SHA verification; request serialisation (tool_choice/logprobs/optional temperature).
- Integration: mock OpenAI server returning tool calls + logprobs → reflex accept/escalate paths end to end, T2 receives hand-off context.
- Engine: CI smoke test starts the packed `llama-server` with a tiny GGUF and calls `/v1/chat/completions` with tools on both arches; x86_64 pack must not use AVX2 in the baseline variant (run under `sysctl`-reported features / `-DGGML_AVX2=OFF` check).
- Bench harness `scripts/stress/reflex-bench.sh`: 30 fixed utterances → tier, tool, latency; run on the Mac Pro and record in `docs/stress-report.md`.
- Tests never touch the user's real config, Keychain, or their llama-servers.

## 7. Model-selection gate (resolves D7 vs D9)
On first enable, after download, the manager runs 5 warm reflex calls. If LFM3-1.7B p50 > 1.0 s on this machine, Xenon offers (and, on `x86-avx`, pre-selects) Qwen3-0.6B, telling the user why. The choice is stored per CPU profile.

## 8. Rollout / slices
See GitHub issues labelled `reflex` (one per vertical slice): provider plumbing + Anthropic temperature fix → T0 intent rules → engine pack CI → engine manager + downloads → reflex tier T1 + escalation → Settings/onboarding/badge/cap → routing log + stats → bench + model gate → audio evaluations.

## 9. Risks
- LFM3 licence (< $10M revenue): shown at download; Apache fallback always available.
- Illegal instruction on old Intel: own engine build with runtime CPU dispatch; smoke test on the Mac Pro before release.
- Prefix-cache misses make T1 slow (~8 s for 1.5k tokens on Xeon): keep prompt byte-stable; test asserts prefix stability.
- Small-model mistakes on typing/deleting tools (D8): confirmation gates + E3/E4; revisit after log data.
- Anthropic compat ignores logprobs/strict: fine — T1 never runs on Anthropic.

## 10. Open items (not blocking)
- Offline LoRA training may use Python outside the shipped app — confirm when the fine-tune phase starts.
- Detect XeonLLM (GPL, separate app) on GCN Macs as a GPU thinker option — preset already exists; no bundling.

# Reflex cascade via a managed llama-server sidecar

Date: 2026-12-04 · Status: accepted · Spec: [docs/specs/reflex-cascade.md](../specs/reflex-cascade.md)

Xenon gains a tiny local "reflex" tier (rules → small model → big thinker model). The small model runs in **llama.cpp's `llama-server`, started and supervised by Xenon as a sidecar on 127.0.0.1**, and is called through the existing `OpenAICompatProvider`.

Why not embed (`llama-cpp-2`, mistral.rs, candle):
- ADR-0003 keeps one provider path (OpenAI-compatible HTTP); llama-server already supports tools (`--jinja`), grammar/JSON-schema constraints, logprobs, prompt caching, runtime LoRA and speculative decoding.
- Embedding grows the universal binary and the `llama-cpp-2` x86_64 default build is SSE-only; a separate engine can be rebuilt/upgraded without an app release.
- Engine crashes cannot take down the pet.

Consequences:
- Xenon publishes its own engine packs (arm64 Metal; x86_64 with `GGML_CPU_ALL_VARIANTS`, Metal off because upstream Metal is broken on AMD GPUs). They are downloaded on enable, SHA-256 verified; the DMG does not grow.
- No Python, no LiteLLM (ADR-0001). All providers are reached via `/v1/chat/completions`.
- `temperature` becomes optional per profile (Anthropic compat rejects < 1 on Claude 4.7+).

# Local pack: one-screen first run, duplex voice, Mail + MCP catalog

Date: 2026-12-05 · Status: accepted · Builds on: [reflex-cascade.md](reflex-cascade.md), ADR-0009, ADR-0010

## 1. Goal

A user downloads the ~65 MB DMG, opens Xenon, and in **one screen** gets a fully local companion:
Xenon detects the Mac, recommends a pack, and downloads everything it needs into its app-data folder —
inference engine, reflex (decision + tool) model, speech-to-text, voice activity detection, wake word,
and neural voice. Big or complex tasks go to providers the user connects (local or online APIs).
Email and other "agentic plugins" come from built-in Mail.app tools and a one-click MCP catalog.
Everything stays small on disk and in RAM, and replies feel instant and duplex.

Today a DMG user has **no voice models**: whisper, Silero VAD, Kokoro and the wake model only arrive
via the developer script `scripts/fetch-models.sh`. That gap is the main fix.

## 2. Decisions (grilled 2026-12-05)

| # | Decision |
|---|----------|
| L1 | "Full duplex" v1 = **duplex pipeline**: STT → reflex/thinker → streaming TTS, with mic open while Xenon speaks (echo-cancelled), barge-in on real speech, short backchannels. No end-to-end speech model yet (LFM3-Audio speech output via llama-server is unverified; slow on Intel). |
| L2 | Email = **both**: built-in Mail.app tools (read-only by default; send goes through the existing confirmation gate) **and** an MCP catalog for everything else. |
| L3 | Pack list = **signed remote manifest** (Ed25519, public key baked into the app) fetched from our GitHub release; bundled manifest is the offline fallback and the floor. |
| L4 | First run = **one screen**: detected Mac + recommended tier (Lite / Standard / Full) + one Download with per-item progress; then optional Providers and Plugins cards. |
| — | The reflex model *is* the decision model (self-escalation, reflex-cascade.md §3). No separate router model. |
| — | Downloads go to `models_dir()` (`~/Library/Application Support/com.xenon.app/models`) and the engine dir from #5. SHA-256 verified, resumable, atomic rename. Placeholder hashes refused. |

## 3. Pack manifest v2 (`src-tauri/assets/pack-manifest.json`)

Extends `reflex-models.json` (keep reading it for compatibility, or fold it in).

```jsonc
{
  "schema": 2, "serial": 1, "issued": "2026-12-05",
  "engine": { … as reflex-models.json … },
  "components": [
    { "id": "stt-whisper-base-en", "kind": "stt", "file": "ggml-base.en.bin", "url": "…", "sha256": "…", "size": 0, "licence": "MIT", "licence_url": "…" },
    { "id": "wake-whisper-tiny-en", "kind": "wake", … },
    { "id": "vad-silero-v6.2.0", "kind": "vad", … },
    { "id": "tts-kokoro-multi-v1_0", "kind": "tts", "archive": "tar.bz2", "dir": "kokoro-multi-lang-v1_0", … },
    { "id": "reflex-lfm3-1.7b", "kind": "reflex", "requires_accept": true, … }
  ],
  "tiers": {
    "lite":     { "components": ["vad…", "wake…", "stt…", "tts…"], "note": "voice only; agent uses your provider" },
    "standard": { "components": [ …lite, "engine", "reflex-qwen3-0.6b" ] },
    "full":     { "components": [ …lite, "engine", "reflex-lfm3-1.7b" ] }
  },
  "recommend": [ { "if": { "arch": "arm64", "ram_gb_min": 8 }, "tier": "full" },
                 { "if": { "profile": "x86-avx" }, "tier": "full", "reflex": "lfm3-1.7b" }, … ]
}
```

- **Device detection** (`DeviceInfo`): arch, CPU brand, physical/logical cores, CpuProfile (from #5), RAM GB,
  GPU name(s) (via `system_profiler SPDisplaysDataType -json` or IOKit), free disk in app-data volume,
  macOS version. Shown to the user; used by `recommend`.
- Existing installs are detected: a component whose file is present with a matching hash counts as installed
  (the files `fetch-models.sh` placed are adopted, not re-downloaded).
- Config paths (`whisper_model_path`, `vad_model_path`, `wake_model_path`, TTS dir, `reflex_model`) are set
  from the installed pack **only when the user has not customised them** (still at default).

## 4. Signed remote manifest (ADR-0010)

- URL: `https://github.com/<repo>/releases/download/pack-manifest/pack-manifest.json` + `.sig` (detached
  Ed25519 over the exact bytes). Repo slug comes from the existing updater constant.
- Accept only if: signature verifies against the baked public key, `schema` known, `serial` > bundled
  serial (no rollback; remember highest accepted serial in state), every URL is `https` on an allow-list
  (`huggingface.co`, `github.com`, `objects.githubusercontent.com`, `release-assets.githubusercontent.com`).
- Check at most once a day and on Settings → Local pack → "Check for newer models". Never auto-download:
  show "Newer model available: X (size)" with Upgrade.
- `scripts/sign-manifest.sh` signs with a key from env `XENON_MANIFEST_KEY` (never in repo);
  `scripts/gen-manifest-key.sh` prints a new keypair (public half goes into `src-tauri/assets/manifest.pub`).
  Workflow `manifest.yml` publishes on demand using the repo secret.
- Dependency: `ed25519-dalek` (BSD-3) or equivalent permissive crate.

## 5. First-run screen (onboarding)

One screen, before/alongside permissions:

```
Your Mac: Mac Pro (Xeon E5-2697 v2, 12 cores, AVX) · 64 GB RAM · FirePro D700 · 412 GB free
Recommended: Full local (1.4 GB) — voice + fast local brain, works offline
  ( ) Lite 0.4 GB   (•) Full 1.4 GB   ( ) Custom…
  [x] I accept the LFM Open License (link)            [Download all]
  ✓ Voice activity 2 MB  ▓▓▓▓░ Speech-to-text 142 MB  … Fast brain 1.1 GB  · ETA 1 m
Then:  [Connect a big model (optional)]   [Add plugins: Mail, MCP (optional)]
```

- Downloads run in the background; closing the window does not cancel. The pet reacts (no new Pet State).
- Settings gets a **Local pack** section: same device line, components table (installed / size / licence /
  update available / remove), "Check for newer models", total disk used.

## 6. Duplex voice (L1)

- Mic stays open while speaking; echo cancellation so Xenon does not hear itself. Prefer Apple Voice
  Processing I/O (`kAudioUnitSubType_VoiceProcessingIO`) for capture when available; fall back to the current
  path with the existing energy/sensitivity barge-in. No GPL (no speex GPL forks; speexdsp BSD is OK).
- Barge-in fires on VAD speech ≥ 250 ms over the echo-cancelled signal; TTS stops within 150 ms; the new
  utterance is captured from its start (keep a 500 ms pre-roll ring buffer).
- Backchannel: on long thinker turns (> 1.2 s before first token) speak a short cached filler ("mm, one sec")
  once; pre-synthesised at startup, so zero extra latency. Toggle in Settings, default on.
- Measured targets on the Mac Pro: end-of-speech → first audio ≤ 1.2 s for reflex turns; barge-in stop ≤ 150 ms.

## 7. Mail.app tools (L2)

- Tools: `mail_unread(limit≤20, mailbox?)`, `mail_search(query, limit≤20)`, `mail_read(id)` (body truncated to
  4 k chars), `mail_send(to, subject, body)` — send is **risky** and goes through the existing confirmation gate
  and is listed as such in the tool schema. Implemented with `osascript` against Mail.app; first use triggers the
  macOS Automation prompt (the user grants it; Xenon never changes TCC).
- Results are summarised by the agent; nothing is logged unless the routing log text option is on.
- Not added to the reflex tool set except `mail_unread` (intent rule: "check my email").

## 8. MCP catalog (L2)

- `src-tauri/assets/mcp-catalog.json`: curated entries (id, name, description, transport, command/args or URL,
  required env/secret names with help links, runtime needed: `node`/`uvx`/`none`, homepage).
  Initial set: filesystem, GitHub, Google Calendar/Gmail (community or official, whichever is maintained and
  permissively licensed), Fetch, Brave Search, Notion, Slack — the lane verifies each package exists and is
  maintained; drop any that are not.
- Settings → Plugins: catalog cards, "Add" fills the existing MCP server config; secrets go to the Keychain via
  the existing secret store (never config.json). If the runtime is missing, show how to install it (link),
  never install it ourselves.
- Uses the existing `mcp.rs` client; `mcp_test` validates after adding.

## 9. Resource budget

- Reflex sidecar idle-stop after `reflex_idle_minutes` (default 15) without a turn; warm restart on next
  utterance (counted in latency logs). Whisper/TTS idle unload already exists — keep.
- `scripts/measure-ram.sh` reports idle and active RSS including the sidecar; budget: app idle ≤ 150 MB,
  with sidecar loaded ≤ 150 MB + model size × 1.2.

## 10. Issues

1. (#11) Pack manifest v2 + device detection + generic component downloader (voice models in app). 
2. (#12) Signed remote manifest (ADR-0010), sign/keygen scripts, publish workflow.
3. (#13) First-run one-screen Local pack + Settings Local pack section.
4. (#14) Duplex voice: AEC, pre-roll barge-in, backchannel filler, reflex idle-stop.
5. (#15) Mail.app tools + "check my email" intent.
6. (#16) MCP catalog + Settings Plugins.

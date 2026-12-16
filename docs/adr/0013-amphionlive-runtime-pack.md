# ADR-0013: Optional AmphionLive runtime pack, no app-bundled Python

Date: 2026-12-09. Status: accepted; real `amphion-rt` artifact pending.

## Context

AmphionLive-1.0 needs a pack-local Apple Silicon MLX runtime. The app must not
ship or inherit host Python. Pipeline voice remains default; AmphionLive is an
optional `voice_engine="amphionlive"` session engine on macOS arm64 + macOS 14+,
with per-session pipeline fallback. Model sizes `1.7b`, `4b`, `9b` and
`amphion-talker-qwen3tts` remain separate verified packs. Optional `memory`
and serialized `delegate` use Xenon's thinker/agent providers; inner `Speak` is
progress, not Kokoro.

ADR-0001 forbids Python in Xenon itself. This ADR narrows that rule: no Python
in the app, repo tests, or app-bundled runtime; an optional downloaded
`amphion-rt` pack may contain relocatable CPython 3.12 + pinned wheels + the
pinned upstream `AmphionTeam/AmphionLive` server at
`7899b258321d95526f1df1a522b6e7b46c6a081d`. Nothing in `amphion-rt` runs
unless the user installs it.

## Runtime pack

`AmphionServer` starts only a child it spawned:

```text
models/amphion/amphion-rt/
  python/                 relocatable CPython 3.12
  site-packages/          pinned dependencies + `amphionlive_mlx`
  mac/run_wav.py          upstream verification helper
  mac/...                 upstream macOS helpers shipped by the runtime pack
  LICENSES/               scan + preserved license/notice files
```

Pinned command:

```text
python -m amphionlive_mlx.server
  --model-dir models/amphion/amphion-<size>
  --host 127.0.0.1 --port <ephemeral>
  --talker-backend mlx-audio
  --mlx-audio-model models/amphion/amphion-talker-qwen3tts
  --voice serena
```

`python` is `amphion-rt/python/bin/python3`. CWD is `amphion-rt`.
`.env_clear()` then sets only app-data logs/cache/HF dirs, `PYTHONHOME`,
`PYTHONPATH=amphion-rt/site-packages`, `PYTHONNOUSERSITE=1`,
`PYTHONDONTWRITEBYTECODE=1`, `PYTHONUNBUFFERED=1`, pack-local `PATH`, offline
HF (`HF_HUB_OFFLINE`, `TRANSFORMERS_OFFLINE`, `HF_DATASETS_OFFLINE`,
`HF_HUB_DISABLE_TELEMETRY`). No host `PYTHON*`, model overrides, ports `8080`,
`18140`, `20128`, process-group kills, `killall`, `pkill`, `lsof`, or
`kill_on_drop` for unrelated processes. `Amphion::shutdown` and `AmphionServer`
kill only PIDs spawned by Xenon; ephemeral `127.0.0.1` port only. Shutdown on
app `RunEvent::Exit`; one server; idle shutdown in `worker_amphion`; restart
limits/backoff preserved.

## Build + pin

`scripts/build-amphion-runtime.sh` (`scripts/build-amphion-runtime.sh`) builds
`xenon-amphion-rt-<rev>-arm64.tar.gz` + `.sha256`; `amphion-rt-<rev>`.
Required inputs, never invented:

```text
PYTHON_BUILD_STANDALONE_URL       pinned python-build-standalone URL
PYTHON_BUILD_STANDALONE_SHA256    pinned archive sha256
PYTHON_BUILD_STANDALONE_RELEASE   python-build-standalone release tag (optional metadata)
PYTHON_BUILD_STANDALONE_ARCHIVE   local archive alternative (still sha256-verified)
AMPHIONLIVE_REPO_DIR              upstream checkout @ AMPHIONLIVE_REV
AMPHIONLIVE_REPO_URL              default upstream URL
AMPHIONLIVE_REV                   pinned commit
```

- relocatable CPython 3.12, no system Python
- `uv pip compile --generate-hashes`, generated
  `scripts/amphion-runtime/requirements.in` → `requirements.lock`
- `uv pip install --require-hashes -r requirements.lock`
- `pip check`
- `UV_MACOS_VERSION=14`; `.github/workflows/amphion-runtime.yml` on `macos-15`
- `mx.default_device`, `mlx`, `mlx-lm`, `mlx-audio`, `mac/run_wav.py`
- packed + relocated clean-environment verification, not only source checkout
- license scan preserves `LICENSE*`, `NOTICE*`, `LICENCE*`, `LICENSES/`,
  `.dist-info/RECORD`, `.dist-info/LICENSE*`, `.dist-info/NOTICE*`
- no invented sha256 / URL / size / `frontend_contract_sha256`

Published `amphion-rt-r3` (`r3`, first published revision): verified sha256 +
size; `src-tauri/assets/pack-manifest.json` `amphion-rt` `file`, `url`,
`sha256`, `size` filled; `_comment` TODO removed; `schema=2`, `serial=4`.
Fill required model `frontend_contract.json` / `amphionlive.json` linkage
`frontend_contract_sha256` when publishing pinned models. Keep `amphion-1.7b`,
`amphion-4b`, `amphion-9b`, `amphion-talker-qwen3tts` pins intact. Signed
remote manifest verification remains strict; placeholder checksums (64 zeros,
all-same-char) are rejected; no `amphion-rt` exception. No half-installed dir
on sha mismatch; atomic extraction only after full sha256 verification. Install
requires real `file`, `url`, `sha256`, `size`, artifact, per-file sha256,
license notices, `frontend_contract`, `mac/run_wav.py`, `LICENSE*`, `NOTICE*`,
`LICENSES/`, `.dist-info/RECORD`, `mlx`, `mlx-lm`, `mlx-audio`, Metal and
Apple Silicon verification.

## Verification

Pure protocol / result / memory / invalid / no-provider / long / Unicode /
multi / interrupt / cancel / soak / stress checks:
`scripts/stress/amphion-stress.sh`, `scripts/stress/amphion-stress.sh --quick`;
`src-tauri/examples/amphion_mock_server.rs`. Rust `cargo test`, `cargo clippy
--all-targets -- -D warnings`, `scripts/stress/check-commands.sh`, `node
--check`, inline HTML checks, `git diff --check`. Real model:
`amphion_live_real_pack_smoke` `#[ignore]`, run with `cargo test
amphion_live_real_pack_smoke -- --ignored`; Apple Silicon + full packs; verify
`session.ready`, `output_sample_rate`, `frame_ms=80`, `frontend_contract.json`,
`frontend_contract_sha256`, `amphionlive.json`, `mx.default_device`,
`mac/run_wav.py`, real output, latency/RSS. No real-model claims without output.

## Addendum (2026-12-16 — delegation block, lag fallback, pacing)

Delegation block moved into `session.start.instructions` (block first, user
prompt intact, live context last) because upstream `system_text()` returns
early on non-empty instructions and otherwise never emits its delegation
prompt; `Amphion::run` gained a production lag guard driven by the server's
numeric `frame` (`lag_ms = (sent - server_frame) * frame_ms`, default `2 s`
sustained `10 s`, single notice) that takes the existing per-session
pipeline fallback instead of restarting a server that cannot keep up; real
CI probe gained `--max-lead-frames 6` pacing and a `--delegate-probe`
(5 delegate / 4 direct fixed utterances, precision/recall/accuracy,
`xenon|none|legacy` variants), with an optional guarded 4B probe pinned by
`workflow_dispatch size=4b`.

## Consequences

- Keep existing pipeline voice; no shared config restore; per-session snapshot.
- App code stays Rust + vanilla JS. No new app dependency except
  `tokio-tungstenite`; runtime Python packages live only in optional `amphion-rt`.
- Release docs `RELEASING.md`, `THIRD_PARTY_NOTICES.md`, this ADR,
  `docs/stress-report.md`. Publishing `amphion-rt`, pinned URL + sha256, size,
  generated `requirements.lock`, arm64 `macos-15` CI, relocation, `pip check`,
  `mx.default_device`, license scan, shellcheck, real Apple Silicon smoke are
  pending user action / verification.

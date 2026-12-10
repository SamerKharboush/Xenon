# Releasing Xenon

## Optional AmphionLive runtime pack (`amphion-rt`)

Pipeline voice remains default; AmphionLive is optional Apple Silicon
(`arm64`, macOS 14+, 16 GB minimum; sizes `1.7b`, `4b`, `9b`; `1.7b` 16–23 GB,
`4b` 24–35 GB, `9b` 36+ GB; `9b` warns under 32 GB; `AmphionLive needs an
Apple Silicon Mac` on unsupported systems; installing `amphion-rt` or any
`amphion-*` component on non-arm64 is refused with that error). Keep model
`amphion-1.7b`, `amphion-4b`, `amphion-9b`, `amphion-talker-qwen3tts`,
`frontend_contract.json`, `amphionlive.json`, `frontend_contract_sha256`,
per-file sha256 + size + URL verified. No invented sha256 / URL / size. Keep
`schema=2`, `serial=4`; do not alter pinned `amphion-*`.

**`r3` is the first published revision.** `amphion-rt` pins the published
artifact: `file="xenon-amphion-rt-r3-arm64.tar.gz"`,
`url="https://github.com/SamerKharboush/Xenon/releases/download/amphion-rt-r3/xenon-amphion-rt-r3-arm64.tar.gz"`,
`sha256="97388c0dca12e2948529629063400503e191e60dbd54b0b42bde4edba9d50e0a"`,
`size=126247663`, `archive="tar.gz"`, `dir="amphion-rt"`; sha256 sidecar
matches; size is the archive byte count; unpacked ~488 MB; tarball root
`amphion-rt/` containing `UPSTREAM_REV=7899b258321d95526f1df1a522b6e7b46c6a081d`,
`python/`, `site-packages/`, `mac/`, `LICENSES/`; `licence="mixed permissive CPython PSF-2.0 + deps per LICENSES/"`;
`licence_url="https://github.com/SamerKharboush/Xenon/releases/tag/amphion-rt-r3"`.
Apple Silicon only. Placeholder checksums (64 zeros, all-same-char, classic
`0123456789abcdef` repetition), invalid sha256, empty URL / file, and size=0
are rejected everywhere; no special-case for `amphion-rt`.

Build real `amphion-rt` on `macos-15` arm64 with
`scripts/build-amphion-runtime.sh`. Required pinned `python-build-standalone`
URL + sha256 env `PYTHON_BUILD_STANDALONE_URL` /
`PYTHON_BUILD_STANDALONE_SHA256`; optional `PYTHON_BUILD_STANDALONE_RELEASE`,
`PYTHON_BUILD_STANDALONE_ARCHIVE`; `AMPHIONLIVE_REPO_DIR`, `AMPHIONLIVE_REPO_URL`,
`AMPHIONLIVE_REV=7899b258321d95526f1df1a522b6e7b46c6a081d`. Relocatable CPython
3.12; `UV_MACOS_VERSION=14`; generated `scripts/amphion-runtime/requirements.in`
→ `requirements.lock` (main set) plus `requirements-mlx-audio.lock`
(`mlx-audio==0.6.10`, installed `--no-deps`); `uv pip compile
--generate-hashes`; `uv pip install --require-hashes`; scoped `pip check`
(mlx-audio's uninstalled declared deps filtered); `mx.default_device`;
`mlx`, `mlx-lm`, `mlx-audio` incl. the Qwen3-TTS model class,
`mac/run_wav.py`; packed + relocated clean-env checks; pack unpacked +
tarball sizes printed to the job summary; `shellcheck`
(installed with `brew install shellcheck` in CI; skipped with a notice if brew
fails — never failing the build); `bash -n`; license gate
`scripts/amphion-runtime/licence-gate.py`, which fails the job on GPL/AGPL (any
version) in any installed distribution's `License` / `License-Expression` /
classifiers and accepts LGPL only for distributions listed in
`scripts/amphion-runtime/licence-allow.txt` (empty by default), applies
reviewed unknown-metadata overrides from
`scripts/amphion-runtime/licence-overrides.txt` (numpy/scipy BSD-3-Clause,
verified from the wheels' LICENSE files; overrides never apply to
GPL/LGPL metadata), printing the
full licence table to the job summary; license preservation (`LICENSE*`,
`NOTICE*`, `LICENCE*`, `LICENSES/`, `.dist-info/RECORD`, `.dist-info/LICENSE*`,
`.dist-info/NOTICE*`).

### Publishing a pack revision

`.github/workflows/amphion-runtime.yml` runs on the tag push
`amphion-rt-rN` (branch pushes to `ci/amphion-rt` and `workflow_dispatch` build
+ smoke only, no release; the release job runs only for tags).

1. **Build + publish**: pushing tag `amphion-rt-rN` makes CI set
   `PACK_REV=rN` (the tag suffix — never derived from the upstream SHA; branch
   builds use `ci-<short sha>`), build the pack, record the pinned upstream
   commit in `amphion-rt/UPSTREAM_REV`, run the license gate + stress gates, and
   publish a GitHub release whose **tag is the pushed tag exactly**
   (`amphion-rt-rN`) with assets `xenon-amphion-rt-rN-arm64.tar.gz` +
   `.sha256`. Release notes carry the upstream `AMPHIONLIVE_REV`.
2. **Manifest**: copy `sha256`, `size`, `url`, and `file` from the release
   summary into the `amphion-rt` entry of `src-tauri/assets/pack-manifest.json`,
   and remove any `_comment` TODO. Keep `schema=2`, `serial=4`. (The `r3`
   revision above is the first published revision.)
3. **Bump serial + sign**: bump `serial` in the manifest (no rollback per
   ADR-0010), then sign it with `scripts/sign-manifest.sh`
   (`XENON_MANIFEST_KEY`, never committed) and publish via the manifest
   workflow.

Runtime pack layout: `amphion-rt/python`, `site-packages`, `mac`, `LICENSES`,
`UPSTREAM_REV`; pinned by the Rust test
`amphion::tests::amphion_rt_pack_layout_relative_paths_pinned` and
`src-tauri/src/amphion.rs` (`AMPHION_RUNTIME_UPSTREAM_REV`,
`AMPHION_SERVER_MODULE`).

Publish only after sha256 + size + file + URL verified, with the license gate
green and the manifest `serial` bumped + signed per ADR-0010. Keep
`frontend_contract_sha256` linkage and `mac/run_wav.py`. Real Apple Silicon
smoke `amphion_live_real_pack_smoke` `#[ignore]`, `cargo test
amphion_live_real_pack_smoke -- --ignored`; verify `session.ready`,
`output_sample_rate`, `frame_ms`, `frontend_contract`, `mx.default_device`,
`mlx`, `mlx-lm`, `mlx-audio`, real output, latency/RSS;
`docs/stress-report.md`, `docs/adr/0013-amphionlive-runtime-pack.md`,
`THIRD_PARTY_NOTICES.md`. No claims without output. No Python in app/tests;
optional pack-local Python only. No commits/pushes from automated tasks unless
explicitly requested. See ADR-0013 + `FINAL REPORT`.

Xenon ships as a universal (Intel + Apple Silicon) `.dmg`, built by GitHub
Actions and published to [GitHub Releases](https://github.com/SamerKharboush/Xenon/releases).
The build is signed with a **stable self-signed identity** when the signing
secrets are configured, and **ad-hoc** otherwise (ADR-0007, ADR-0012); it is
never notarized, so users bypass Gatekeeper with right-click → Open on first
launch. See [Code signing](#code-signing).

## Versioning

`Xenon_<version>_universal.dmg` uses the version in **`src-tauri/tauri.conf.json`**.
`src-tauri/Cargo.toml` (and therefore the running app's `CARGO_PKG_VERSION`) must
match it. The release workflow **fails** if a tag's version differs from
`tauri.conf.json`, so a mismatch can never publish a mislabelled DMG.

## Cutting a release

1. Make sure `main` is green (CI: build + test + clippy + JS check).
2. Bump the version and tag locally — this **does not push**:

   ```bash
   scripts/release.sh 0.3.0
   ```

   It updates `tauri.conf.json`, `Cargo.toml` and `Cargo.lock`, commits
   `release: v0.3.0`, and creates the annotated tag `v0.3.0`.

3. Push both the commit and the tag:

   ```bash
   git push origin main
   git push origin v0.3.0
   ```

    The push of `v*` triggers `.github/workflows/release.yml`, which:

    1. builds the universal app bundle (`cargo tauri build --bundles app`);
    2. re-signs it with `scripts/sign-app.sh` — stable self-signed identity
       (`designated => identifier "com.xenon.app" and certificate leaf = H"…"`)
       when `XENON_SIGN_P12` / `XENON_SIGN_P12_PASSWORD` secrets are set, so
       macOS TCC **and** Keychain "Always Allow" survive updates; otherwise
       ad-hoc with `designated => identifier "com.xenon.app"` (a cdhash
       signature loses grants on every build);
    3. packages the signed app into `Xenon_<ver>_universal.dmg` with
       `scripts/make-dmg.sh` (background + drag-to-Applications layout);
    4. zips the `.app` (`ditto -c -k --keepParent`, signature preserved),
       computes `SHA256SUMS`, and creates the GitHub Release with notes from the
       commits since the previous tag.

    ### Local build

    ```bash
    cd src-tauri && cargo tauri build --bundles app
    scripts/sign-app.sh src-tauri/target/release/bundle/macos/Xenon.app
    scripts/make-dmg.sh src-tauri/target/release/bundle/macos/Xenon.app dist/Xenon_local.dmg
    ```

    Only the `xenon` binary is bundled (`autobins = false` in `Cargo.toml`);
    the mock MCP server used by tests runs inside the test executable, so
    `Xenon.app/Contents/MacOS/` stays clean and `codesign` succeeds. CI runs
    `cargo test` (mock tests included) before any bundle step.

    > Users upgrading from v0.2.0 must re-grant Microphone and Screen Recording
    > once: the earlier build was cdhash-signed, so macOS treats it as a
    > different app. This is a one-time step.

### Manual trigger

`release.yml` also has **workflow_dispatch**. Run it against `main`; it derives
the tag from `tauri.conf.json` and creates the release for that version. Use
this only to rebuild a release (e.g. after a CI flake) — do not use it to
publish a version that was never tagged.

## Code signing

Releases are signed with a **stable self-signed code-signing certificate**
(CN "Xenon Code Signing", leaf SHA-1
`C9C21D7DD84676DCC1C670E78BD324E1DF92B04D`) — no Apple Developer ID, still not
notarized (ADR-0012). The stable leaf keeps TCC grants (Screen Recording,
Accessibility, Microphone) and Keychain "Always Allow" across updates.

The **private key never enters the repo**. Configure two repository secrets
(Settings → Secrets and variables → Actions):

- `XENON_SIGN_P12` — base64 of the PKCS#12 bundle (cert + private key).
- `XENON_SIGN_P12_PASSWORD` — the PKCS#12 password.

`release.yml` imports them into a throwaway keychain, signs, and deletes the
keychain in an `always()` step. **If either secret is absent the build falls
back to ad-hoc signing** with a warning — forks and local builds need no
certificate. To sign locally with the identity:

```bash
export XENON_SIGN_IDENTITY=C9C21D7DD84676DCC1C670E78BD324E1DF92B04D  # or the cert name
export XENON_SIGN_KEYCHAIN=build.keychain   # optional
scripts/sign-app.sh src-tauri/target/release/bundle/macos/Xenon.app
```

The in-app updater accepts a downloaded bundle signed either the old ad-hoc way
(identifier only) or with the leaf above; once the running app is itself
cert-signed it requires the same leaf (no downgrade to ad-hoc).

> **One-time re-grant:** moving a user from an ad-hoc-signed build (≤ the last
> ad-hoc release) to the first cert-signed build invalidates their existing
> TCC and Keychain grants **once**. They re-grant Microphone / Screen Recording
> / Accessibility and click "Always Allow" once more; after that, grants
> persist across updates.

## What gets published

Each release attaches:

- `Xenon_<ver>_universal.dmg` — the installer.
- `Xenon_<ver>_universal.app.zip` — zipped `Xenon.app` (via `ditto`, so macOS
  bundle metadata survives).
- `SHA256SUMS` — SHA-256 of both artifacts.

## Engine packs

The reflex tier runs a managed `llama-server` sidecar (spec §4.2, ADR-0009).
Its engine packs are built by `.github/workflows/engine.yml` and published as
assets on a GitHub release named `engine-<llama-build>` — separate from the app
release, so the engine can be upgraded without shipping a new DMG.

Cut an engine release:

1. Pick a llama.cpp build tag `>= b11960` (LFM3 support), e.g. `b12977`.
   Append `-rN` for a re-build of the same llama.cpp tag, e.g. `b12977-r2`:
   the `-rN` suffix only namespaces the artifact names
   (`xenon-engine-b12977-r2-<arch>.tar.gz`) and is stripped for the git clone,
   so a fix that does not change the llama.cpp revision can still be published
   under a fresh name.
2. Either push a tag `engine-<tag>` (builds + smoke-tests + publishes), or run
   the **Engine pack** workflow via *workflow_dispatch* with the `llama_tag`
   input to build and smoke-test without publishing:

   ```bash
   gh workflow run engine.yml -f llama_tag=b12977
   ```

3. The matrix builds `arm64` on `macos-15` (Metal embedded) and `x86_64` on
   `macos-15-intel` (`GGML_CPU_ALL_VARIANTS`, Metal off, runtime dispatch so
   Ivy Bridge gets the `ivybridge` AVX+F16C variant and newer CPUs AVX2). Each
   job runs `scripts/build-engine.sh` then `scripts/smoke-engine.sh` (starts
   the packed server on a free loopback port with a pinned Qwen3-0.6B GGUF and
   asserts a tool call).
4. **Dependency check.** Both scripts run `scripts/check-engine-deps.sh`, which
   fails the build if any Mach-O in the pack links anything other than
   `/usr/lib/*`, `/System/*`, or an `@rpath`/`@loader_path`/`@executable_path`
   entry that resolves inside the pack. This is what stops a `llama-server`
   that links Homebrew OpenSSL (`/usr/local/opt/openssl@3/…`) without bundling
   it — such a pack launches on the CI runner but not on a Mac without Homebrew.
   The build also sets `-DLLAMA_OPENSSL=OFF` (and `-DLLAMA_CURL=OFF`): the
   sidecar only ever serves `http://127.0.0.1`, so it needs no TLS.
5. On a tag push, both `xenon-engine-<tag>-<arch>.tar.gz` files and their
   `.sha256` are attached to the `engine-<tag>` release.

Local rebuild + smoke (macOS):

```bash
scripts/build-engine.sh x86_64 b12977 scripts/stress/out/engine
scripts/smoke-engine.sh scripts/stress/out/engine/xenon-engine-b12977-x86_64.tar.gz
```

The engine is downloaded on first enable, SHA-256 verified against the
`.sha256` asset, quarantine-stripped, and installed to
`~/Library/Application Support/xenon/engines/<build>/` (spec §4.2).

## In-app updates

The app checks `GET /releases/latest` 10 s after launch (if the last check was >
6 h ago), every 6 h while running, and whenever Settings opens. When a newer
version exists:

- the pet shows a bubble: **"Update to vX.Y.Z available"**;
- a tray item **"Update to vX.Y.Z…"** appears; clicking it downloads the DMG to
  `~/Downloads`, verifies its SHA-256 against `SHA256SUMS`, mounts it read-only,
  verifies the bundle identifier/version/signature, stages a copy beside the
  running app, moves the old app to the Trash, swaps in the new bundle, strips
  quarantine, and relaunches;
- the tray always has **"Check for Updates…"**, which reports the result in the
  bubble;
- Settings → **Updates** can force a check, show the last result, **Install &
  Restart**, and **Skip this version**.

If the running app is not in a writable `/Applications` (e.g. it was run from
another folder or is AppTranslocated), the updater opens the DMG and asks the
user to drag Xenon to Applications instead. The last-check timestamp and skipped
version persist in the config file.
## Pack manifest

The app can pick up newer engines/models WITHOUT an app release: it fetches
`https://github.com/<repo>/releases/download/pack-manifest/pack-manifest.json`
(+ `.sig`) — a detached **Ed25519** signature over the exact file bytes — at
most once per 24 h, 10 s timeout, never on the startup path, never
auto-downloads (docs/adr/0010, `docs/specs/local-pack.md` §4). A remote
manifest is used only if the signature verifies against the public key baked
into the app (`src-tauri/assets/manifest.pub`), `schema` is known, `serial` is
greater than both the bundled serial and the highest previously accepted
serial (state kept in a small file under the app config dir, not
`config.json`), every URL is `https` on the allow-list (`huggingface.co`,
`github.com`, `objects.githubusercontent.com`,
`release-assets.githubusercontent.com`), and every component has a real
non-placeholder sha256. The accepted manifest + signature are cached on disk
and re-verified on load. Otherwise the bundled manifest is used and the
reason is logged.

Until the key below is generated, `assets/manifest.pub` is a placeholder and
remote verification **fails closed** ("no manifest key configured").

One-time setup (keygen once):

```bash
scripts/gen-manifest-key.sh --write-pub
```

This writes the public half into `src-tauri/assets/manifest.pub`, commits
nothing, and prints the matching **private** key ONCE to stdout. Store it as
the repo secret **XENON_MANIFEST_KEY** (Settings → Secrets and variables →
Actions). **Never commit the private key.** (Signing lives in
`src-tauri/examples/sign_manifest.rs`; no openssl/python needed.)

Per release of a newer pack manifest:

1. Edit `src-tauri/assets/pack-manifest.json`: **bump `serial`** (monotonic;
   apps refuse rollback to `serial` ≤ bundled / ≤ highest accepted), set real
   sha256 + size + allow-listed https URLs for every component/engine asset.
2. Commit, then run the **Pack manifest** workflow
   (`.github/workflows/manifest.yml`, `workflow_dispatch`) — or locally:
   `XENON_MANIFEST_KEY=… scripts/sign-manifest.sh src-tauri/assets/pack-manifest.json`.
3. The workflow uploads `pack-manifest.json` + `pack-manifest.json.sig` to
   the `pack-manifest` release tag (`--clobber`, tag created if missing).

Rotating the key: re-run `scripts/gen-manifest-key.sh --write-pub`, update
XENON_MANIFEST_KEY, ship an app release (the pubkey is compiled in); apps on
old builds will reject manifests signed by the new key until updated.

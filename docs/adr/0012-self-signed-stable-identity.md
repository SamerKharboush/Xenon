# Self-signed stable code-signing identity

Date: 2026-12-06 · Status: accepted · Builds on: [0007-universal-binary-unsigned-dmg-single-binary.md](0007-universal-binary-unsigned-dmg-single-binary.md)

Xenon stays free of a paid Apple Developer ID and is still **not notarized** (ADR-0007, Gatekeeper right-click→Open remains). But macOS keys two things off the app's code-signing **designated requirement (DR)**:

- **TCC grants** (Screen Recording, Accessibility, Microphone, Keychain automation).
- **Keychain "Always Allow"** access to the `com.xenon.app` items (`provider-keys`, `Primary`, MCP `mcp:…`, `search:…`).

With pure ad-hoc signing (`codesign --sign -`), even `designated => identifier "com.xenon.app"`, each build has a different `cdhash`, so for an ad-hoc app macOS can treat every update as a different app and silently drop grants / re-ask the Keychain. Users see repeated permission prompts and repeated login-password prompts after updating.

## Decision

Sign releases with a **stable self-signed code-signing certificate** ("Xenon Code Signing"), still no Developer ID, still no notarization.

- Certificate leaf SHA-1: `C9C21D7DD84676DCC1C670E78BD324E1DF92B04D`. **Public**; committed; pinned in code (`updater::CERT_LEAF_SHA1`).
- Designated requirement:

  ```
  designated => identifier "com.xenon.app" and certificate leaf = H"C9C21D7DD84676DCC1C670E78BD324E1DF92B04D"
  ```

- The **private key never enters the repository**. CI receives it as base64 PKCS#12 in repo secret `XENON_SIGN_P12` + `XENON_SIGN_P12_PASSWORD`, imported into a throwaway keychain, used once, deleted. See `.github/workflows/release.yml`.
- **Fallback preserved**: when the secrets are absent, `scripts/sign-app.sh` signs ad-hoc with the old `designated => identifier "com.xenon.app"` exactly as before; a fork or local build needs no certificate. `XENON_SIGN_IDENTITY` (+ optional `XENON_SIGN_KEYCHAIN`) selects the stable identity locally.
- The in-app updater (`updater::dr_acceptable`) accepts a downloaded bundle whose DR is **either** the old identifier-only one **or** identifier + the known leaf, **unless the running app itself is certificate-signed** — then it **requires the same leaf hash** (no downgrade to ad-hoc, which would otherwise admit a tampered release asset).
- No hardened runtime (`--options runtime`) is added; it was not used before.
- Nothing here writes or reads TCC; no `tccutil`. The **one-time re-grant** on the first update that moves a user from ad-hoc → cert-signed applies once; see RELEASING.md.

## Consequences

- Permissions and Keychain grants survive updates once a user is on a cert-signed build.
- Moving an existing user from an ad-hoc-signed build to a cert-signed build **invalidates existing TCC + Keychain grants once**; the user re-grants once, then it persists.
- `docs/adr/0010`'s note "Why not reuse codesign … the app is ad-hoc signed" is superseded for app signing; the pack manifest still uses Ed25519 because remote manifests are not code-signed apps.

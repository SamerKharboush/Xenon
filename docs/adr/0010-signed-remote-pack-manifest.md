# Signed remote pack manifest

Date: 2026-12-05 · Status: accepted · Spec: [docs/specs/local-pack.md](../specs/local-pack.md)

Xenon offers newer engines and models without an app release by fetching `pack-manifest.json` from a fixed
GitHub release and verifying a detached Ed25519 signature against a public key compiled into the app.

- The bundled manifest is the offline fallback and the floor: a remote manifest is used only if its signature
  verifies, its `serial` is higher than both the bundled one and the highest previously accepted, and every
  URL is HTTPS on a fixed host allow-list. Each file is still SHA-256 verified on download.
- Nothing downloads automatically; the user is offered an upgrade.
- The private key lives only in a CI secret / the maintainer's machine; never in the repository.

Why not plain HTTPS + SHA list: anyone who can edit the release could point Xenon at arbitrary binaries
(the engine is executable). The pack manifest is not a code-signed app, so it uses a detached Ed25519
signature (the app's own signing is covered separately in
[0012-self-signed-stable-identity.md](0012-self-signed-stable-identity.md)).

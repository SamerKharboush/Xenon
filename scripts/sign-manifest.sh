#!/usr/bin/env bash
# Sign a pack manifest: detached Ed25519 over the EXACT file bytes.
# (docs/adr/0010, docs/specs/local-pack.md §4)
#
#   scripts/sign-manifest.sh <manifest> [out.sig]
#
# Private key comes from env XENON_MANIFEST_KEY (base64 or hex seed; never
# stored in the repo). Writes base64 signature to <out.sig>
# (default `<manifest>.sig`). Signing lives in
# src-tauri/examples/sign_manifest.rs (no openssl/python dependency).
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

if [[ $# -lt 1 ]]; then
  echo "usage: scripts/sign-manifest.sh <manifest> [out.sig]" >&2
  exit 2
fi

if [[ -z "${XENON_MANIFEST_KEY:-}" ]]; then
  echo "sign-manifest: XENON_MANIFEST_KEY is not set (repo secret XENON_MANIFEST_KEY)" >&2
  exit 1
fi

exec cargo run --quiet --manifest-path "$ROOT/src-tauri/Cargo.toml" --example sign_manifest -- sign "$@"

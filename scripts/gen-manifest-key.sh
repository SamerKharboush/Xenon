#!/usr/bin/env bash
# Generate a NEW Ed25519 keypair for the signed remote pack manifest
# (docs/adr/0010, docs/specs/local-pack.md §4).
#
#   scripts/gen-manifest-key.sh [--write-pub]
#
# Prints the new keypair to stdout. The PRIVATE half goes to stdout ONLY and
# is NEVER written to the repo; store it as the repo secret XENON_MANIFEST_KEY.
# With --write-pub the public half replaces src-tauri/assets/manifest.pub.
#
# Signing itself lives in src-tauri/examples/sign_manifest.rs (no
# openssl/python dependency). Run from any directory.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

args=()
if [[ "${1:-}" == "--write-pub" ]]; then
  args+=(--write-pub "$ROOT/src-tauri/assets/manifest.pub")
fi

exec cargo run --quiet --manifest-path "$ROOT/src-tauri/Cargo.toml" --example sign_manifest -- gen-key ${args[@]+"${args[@]}"}

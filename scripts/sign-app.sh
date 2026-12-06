#!/usr/bin/env bash
# scripts/sign-app.sh <path-to-Xenon.app>
#
# Re-sign a Xenon.app with a *stable* designated requirement so macOS (TCC)
# keeps Microphone / Screen Recording / Accessibility grants across rebuilds
# and in-app updates.
#
# Two modes:
#
#   Ad-hoc (default, no XENON_SIGN_IDENTITY):
#       designated => identifier "com.xenon.app"
#     A plain ad-hoc signature still gets a per-build cdhash, so TCC and the
#     Keychain "Always Allow" grant are cdhash-bound in practice and can be
#     lost on every update. This is the offline / no-secrets fallback.
#
#   Stable self-signed identity (XENON_SIGN_IDENTITY set, e.g. in CI):
#       designated => identifier "com.xenon.app" and certificate leaf = H"<sha1>"
#     The leaf hash is stable across builds, so TCC grants and Keychain
#     "Always Allow" survive updates. No Apple Developer ID / notarization
#     (ADR-0007 / ADR-0012); the certificate is self-signed.
#
#     XENON_SIGN_IDENTITY may be a 40-hex SHA-1 fingerprint or a certificate
#     name (resolved with `security find-certificate`). Set XENON_SIGN_KEYCHAIN
#     to sign against a specific keychain (CI uses a temporary one).
#
# The entitlements plist is re-applied so audio-input + network-client stay.
set -euo pipefail

usage() {
    echo "usage: $0 <path-to-Xenon.app>   e.g. $0 src-tauri/target/release/bundle/macos/Xenon.app" >&2
    exit 1
}

[ $# -eq 1 ] || usage

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$1"
# Accept a relative path from the repo root as well as an absolute one.
[[ "$APP" = /* ]] || APP="$ROOT/$APP"
ENTITLEMENTS="$ROOT/src-tauri/Entitlements.plist"

if [ ! -d "$APP" ]; then
    echo "error: no .app at $APP" >&2
    exit 1
fi
if [ ! -f "$ENTITLEMENTS" ]; then
    echo "error: missing entitlements at $ENTITLEMENTS" >&2
    exit 1
fi

# --deep re-signs nested helpers (WebKit/GPU XPC bundles); --entitlements
# re-applies the audio-input/network-client grants. No --options runtime:
# hardened runtime was never used here, so we do not add it now.

if [ -n "${XENON_SIGN_IDENTITY:-}" ]; then
    # Resolve the leaf SHA-1 (uppercase hex) for the designated requirement.
    if [[ "$XENON_SIGN_IDENTITY" =~ ^[0-9A-Fa-f]{40}$ ]]; then
        LEAF="$(echo "$XENON_SIGN_IDENTITY" | tr '[:lower:]' '[:upper:]')"
    else
        KEYCHAIN_ARGS=()
        [ -n "${XENON_SIGN_KEYCHAIN:-}" ] && KEYCHAIN_ARGS=(-keychain "$XENON_SIGN_KEYCHAIN")
        LEAF="$(security find-certificate -c "$XENON_SIGN_IDENTITY" -Z "${KEYCHAIN_ARGS[@]}" 2>/dev/null \
            | awk -F': ' '/^SHA-1/{print toupper($2); exit}')"
        if [ -z "$LEAF" ]; then
            echo "error: could not resolve SHA-1 for identity '$XENON_SIGN_IDENTITY'" >&2
            exit 1
        fi
    fi

    DR="designated => identifier \"com.xenon.app\" and certificate leaf = H\"$LEAF\""
    echo "Signing $APP (stable identity $XENON_SIGN_IDENTITY, leaf $LEAF)…"

    KEYCHAIN_OPT=()
    [ -n "${XENON_SIGN_KEYCHAIN:-}" ] && KEYCHAIN_OPT=(--keychain "$XENON_SIGN_KEYCHAIN")
    codesign --force --deep --sign "$XENON_SIGN_IDENTITY" \
        "${KEYCHAIN_OPT[@]}" \
        --entitlements "$ENTITLEMENTS" \
        -r="$DR" \
        "$APP"

    echo "Verifying…"
    codesign --verify --deep --strict --verbose=2 "$APP"

    echo "Designated requirement:"
    codesign -dr - "$APP" 2>&1 | sed 's/^/  /'

    if codesign -dr - "$APP" 2>&1 | grep -q 'designated => cdhash'; then
        echo "error: designated requirement is a cdhash — grants would not survive rebuilds" >&2
        exit 1
    fi
    if ! codesign -dr - "$APP" 2>&1 | grep -qi "certificate leaf = H\"$LEAF\""; then
        echo "error: designated requirement is missing the expected certificate leaf $LEAF" >&2
        exit 1
    fi

    echo "OK: $APP is signed with the stable identity (leaf $LEAF) and verifies."
else
    echo "Signing $APP (ad-hoc, identifier com.xenon.app)…"
    codesign --force --deep --sign - \
        --entitlements "$ENTITLEMENTS" \
        -r='designated => identifier "com.xenon.app"' \
        "$APP"

    echo "Verifying…"
    codesign --verify --deep --strict --verbose=2 "$APP"

    echo "Designated requirement:"
    codesign -dr - "$APP" 2>&1 | sed 's/^/  /'

    # Fail loudly if the requirement is not the stable identifier one.
    if codesign -dr - "$APP" 2>&1 | grep -q 'designated => cdhash'; then
        echo "error: designated requirement is still a cdhash — grants would not survive rebuilds" >&2
        exit 1
    fi

    echo "OK: $APP is ad-hoc identifier-signed and verifies."
fi
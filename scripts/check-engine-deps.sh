#!/usr/bin/env bash
# Hard dependency check for a Xenon engine pack tree (spec §4.2).
#
# Every Mach-O in the pack may only depend on:
#   - /usr/lib/* and /System/*            (Apple system libraries), or
#   - @rpath / @loader_path / @executable_path entries that resolve to a file
#     that lives inside the pack.
# Anything else — /usr/local, /opt/homebrew, an absolute build-tree path, a
# Homebrew dylib that is not bundled — fails the check. This is what catches a
# llama-server that links Homebrew OpenSSL without shipping it.
#
#   scripts/check-engine-deps.sh <pack-dir>
set -euo pipefail

die() { echo "error: $*" >&2; exit 1; }
[[ $# -eq 1 ]] || { echo "usage: $(basename "$0") <pack-dir>" >&2; exit 2; }
PKG=$1
[[ -d "$PKG" ]] || die "no such dir: $PKG"
PKG=$(cd "$PKG" && pwd -P)

MAIN_EXE=$(find "$PKG" -type f -name llama-server | head -1)
[[ -n "$MAIN_EXE" ]] || die "no llama-server in $PKG"
EXE_DIR=$(dirname "$MAIN_EXE")

# Canonicalize an existing path (resolves .., symlinks). Prints nothing if absent.
canon() {
  [[ -e "$1" ]] || return 1
  realpath "$1"
}

# resolve <file> <dep> <rpaths> -> canonical in-pack path or nothing
resolve() {
  local file=$1 dep=$2 rpaths=$3
  local kind sub base can
  kind=${dep%%/*}
  sub=${dep#*/}
  case "$kind" in
    @loader_path)
      can=$(canon "$(dirname "$file")/$sub") && printf '%s\n' "$can"
      ;;
    @executable_path)
      can=$(canon "$EXE_DIR/$sub") && printf '%s\n' "$can"
      ;;
    @rpath)
      while read -r rp; do
        [[ -n "$rp" ]] || continue
        base=${rp//@loader_path/$(dirname "$file")}
        base=${base//@executable_path/$EXE_DIR}
        can=$(canon "$base/$sub") && { printf '%s\n' "$can"; return 0; }
      done <<< "$rpaths"
      ;;
  esac
}

fail=0
while IFS= read -r -d '' f; do
  file "$f" | grep -q 'Mach-O' || continue
  dir=$(dirname "$f")
  rpaths=$(otool -l "$f" | awk '/LC_RPATH/{g=1} g&&/path /{print $2; g=0}')
  while read -r dep; do
    [[ -n "$dep" ]] || continue
    case "$dep" in
      /usr/lib/* | /System/*)
        continue
        ;;
      @rpath/* | @loader_path/* | @executable_path/*)
        can=$(resolve "$f" "$dep" "$rpaths" || true)
        if [[ -z "$can" || ( "$can" != "$PKG/"* && "$can" != "$PKG" ) ]]; then
          echo "error: $f: dependency '$dep' does not resolve inside the pack" >&2
          fail=1
        fi
        ;;
      *)
        echo "error: $f: disallowed dependency '$dep'" >&2
        echo "       only /usr/lib/*, /System/*, or @-paths resolving inside the pack are allowed" >&2
        fail=1
        ;;
    esac
  done < <(otool -L "$f" | tail -n +2 | awk '{print $1}')
done < <(find "$PKG" -type f -print0)

if (( fail )); then
  echo "error: engine pack has non-relocatable dependencies (see above)" >&2
  exit 1
fi
echo "==> dependency check OK: $PKG"
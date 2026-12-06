#!/usr/bin/env bash
# Build a Xenon engine pack: llama.cpp's llama-server, relocatable, ad-hoc
# signed, tarred + checksummed. See docs/specs/reflex-cascade.md §4.2 and
# docs/research/2026-12-tiny-local-cascade.md ("Build recipe for the engine
# pack").
#
#   scripts/build-engine.sh <arm64|x86_64> <llama.cpp tag> <outdir>
#
# <tag> is bNNNNN or a revision bNNNNN-rN (e.g. b12977-r2). The -rN suffix is
# stripped for the git clone; it only namespaces the output artifact names.
#
# Produces <outdir>/xenon-engine-<tag>-<arch>.tar.gz (+ .sha256) and the
# unpacked tree <outdir>/xenon-engine-<tag>-<arch>/{bin,lib}.
#
# arm64:   Metal on (embedded), GGML_NATIVE=OFF.
# x86_64:  Metal off, GGML_NATIVE=OFF, BUILD_SHARED_LIBS + GGML_BACKEND_DL +
#          GGML_CPU_ALL_VARIANTS so the CPU backend is dispatched at runtime
#          (ivybridge = SSE4.2+AVX+F16C for the Mac Pro's Xeon, haswell+ for
#          newer Intel). No AVX2 in the baseline.
set -euo pipefail

MIN_TAG=b11960 # LFM3 support (spec §4.2)

die() { echo "error: $*" >&2; exit 1; }

usage() {
  echo "usage: $(basename "$0") <arm64|x86_64> <llama.cpp tag> <outdir>" >&2
  exit 2
}

[[ $# -eq 3 ]] || usage
ARCH=$1
TAG=$2
OUT=$3

case "$ARCH" in
  arm64 | x86_64) ;;
  *) die "arch must be arm64 or x86_64, got '$ARCH'" ;;
esac

# Tag must look like bNNNNN or bNNNNN-rN, with NNNNN >= MIN_TAG.
# The llama.cpp git tag is the base tag; -rN only namespaces artifact names.
if [[ "$TAG" =~ ^b([0-9]+)-r[0-9]+$ ]]; then
  LLAMA_TAG="b${BASH_REMATCH[1]}"
else
  LLAMA_TAG="$TAG"
fi
[[ "$LLAMA_TAG" =~ ^b([0-9]+)$ ]] || die "tag must look like bNNNNN or bNNNNN-rN, got '$TAG'"
TAG_NUM=${BASH_REMATCH[1]}
if (( TAG_NUM < ${MIN_TAG#b} )); then
  die "tag $LLAMA_TAG must be >= $MIN_TAG (LFM3 support)"
fi

command -v cmake >/dev/null || die "cmake not found"
command -v git >/dev/null || die "git not found"
command -v codesign >/dev/null || die "codesign not found (macOS only)"

mkdir -p "$OUT"
OUT=$(cd "$OUT" && pwd)
PKG="$OUT/xenon-engine-$TAG-$ARCH"

WORK=$(mktemp -d "${TMPDIR:-/tmp}/xenon-engine.XXXXXX")
cleanup() { rm -rf "$WORK"; }
trap cleanup EXIT

echo "==> cloning ggml-org/llama.cpp@$LLAMA_TAG"
git clone --quiet --depth 1 --branch "$LLAMA_TAG" \
  https://github.com/ggml-org/llama.cpp.git "$WORK/src"

BUILD="$WORK/build"
COMMON=(
  -DCMAKE_BUILD_TYPE=Release
  -DLLAMA_CURL=OFF
  -DLLAMA_OPENSSL=OFF # no HTTPS in the sidecar; Xenon talks http://127.0.0.1 only
  -DGGML_NATIVE=OFF
  -DLLAMA_BUILD_TESTS=OFF
  -DLLAMA_BUILD_EXAMPLES=OFF
  -DLLAMA_BUILD_SERVER=ON
  -DLLAMA_BUILD_TOOLS=ON # required for the llama-server target to exist
  -DCMAKE_OSX_ARCHITECTURES="$ARCH"
  -DCMAKE_OSX_DEPLOYMENT_TARGET=12.0
)

if [[ "$ARCH" == arm64 ]]; then
  COMMON+=(
    -DGGML_METAL=ON
    -DGGML_METAL_EMBED_LIBRARY=ON
  )
else
  COMMON+=(
    -DGGML_METAL=OFF
    -DBUILD_SHARED_LIBS=ON
    -DGGML_BACKEND_DL=ON
    -DGGML_CPU_ALL_VARIANTS=ON
  )
fi

echo "==> configuring ($ARCH)"
cmake -S "$WORK/src" -B "$BUILD" "${COMMON[@]}"

echo "==> building llama-server"
cmake --build "$BUILD" --target llama-server -j "${JOBS:-$(sysctl -n hw.ncpu)}"

# --- collect artifacts -------------------------------------------------------
rm -rf "$PKG"
mkdir -p "$PKG/bin" "$PKG/lib"

# llama-server binary
install -m 0755 "$BUILD/bin/llama-server" "$PKG/bin/llama-server"

# Shared libs go in lib/; GGML_BACKEND_DL backends (.so) must sit beside the
# executable — ggml's default backend search path is the executable dir.
# arm64 Metal embeds the library, but libggml*.dylib still ship.
find "$BUILD" -maxdepth 3 -name '*.dylib' -print0 |
  while IFS= read -r -d '' f; do
    cp -P "$f" "$PKG/lib/$(basename "$f")"
  done
find "$BUILD" -maxdepth 3 -name '*.so' -print0 |
  while IFS= read -r -d '' f; do
    cp -P "$f" "$PKG/bin/$(basename "$f")"
  done

# --- fix rpaths --------------------------------------------------------------
# Binaries link with @rpath and an LC_RPATH into the build tree; point that at
# the pack's lib dir instead so the pack is relocatable. Any absolute
# build-tree dependency is rewritten too.
fix_rpaths() {
  local file=$1 new_rpath=$2
  local rpaths dep
  rpaths=$(otool -l "$file" | awk '/LC_RPATH/{f=1} f&&/path /{print $2; f=0}')
  while read -r r; do
    [[ -n "$r" ]] || continue
    install_name_tool -delete_rpath "$r" "$file"
  done <<< "$rpaths"
  install_name_tool -add_rpath "$new_rpath" "$file"
  otool -L "$file" | tail -n +2 | awk '{print $1}' | while read -r dep; do
    if [[ "$dep" == "$BUILD"* ]]; then
      install_name_tool -change "$dep" "@executable_path/../lib/$(basename "$dep")" "$file"
    fi
  done
}

while IFS= read -r -d '' f; do fix_rpaths "$f" "@loader_path"; done < <(find "$PKG/lib" -type f -print0)
while IFS= read -r -d '' f; do fix_rpaths "$f" "@executable_path/../lib"; done < <(find "$PKG/bin" -type f ! -name llama-server -print0)
fix_rpaths "$PKG/bin/llama-server" "@executable_path/../lib"

# --- verify no build-dir references remain -----------------------------------
if find "$PKG" -type f -print0 | xargs -0 otool -L 2>/dev/null | grep -q "$BUILD"; then
  echo "error: build-dir reference still present after rpath fix:" >&2
  find "$PKG" -type f -print0 | xargs -0 otool -L 2>/dev/null | grep "$BUILD" >&2
  exit 1
fi

# --- hard dependency check ---------------------------------------------------
# Every Mach-O may only depend on /usr/lib, /System, or @-paths resolving inside
# the pack. Catches a Homebrew dylib (e.g. OpenSSL) linked but not bundled.
HERE=$(cd "$(dirname "$0")" && pwd)
"$HERE/check-engine-deps.sh" "$PKG"

# --- ad-hoc sign every Mach-O ------------------------------------------------
while IFS= read -r -d '' f; do
  codesign --force -s - "$f"
done < <(find "$PKG" -type f -print0 | xargs -0 file | grep 'Mach-O' | cut -d: -f1 | tr '\n' '\0')

# --- metadata ----------------------------------------------------------------
cp "$WORK/src/LICENSE" "$PKG/LICENSE"
cat > "$PKG/VERSION" <<EOF
xenon-engine $TAG $ARCH
llama.cpp: https://github.com/ggml-org/llama.cpp/tree/$LLAMA_TAG
built: $(date -u +%Y-%m-%dT%H:%M:%SZ)
EOF

# --- pack --------------------------------------------------------------------
TARBALL="$PKG.tar.gz"
tar -czf "$TARBALL" -C "$OUT" "$(basename "$PKG")"
( cd "$OUT" && shasum -a 256 "$(basename "$TARBALL")" > "$(basename "$TARBALL").sha256" )

echo "==> done"
ls -l "$TARBALL" "$TARBALL.sha256"
#!/usr/bin/env bash
# Builds the rustOmium AppImage (x86_64). Runs on Linux, including WSL:
#
#   packaging/linux/build-appimage.sh [--install-prereqs] [--skip-build]
#                                     [--glibc <ver>] [--version <ver>] [--notices <file>]
#
#   --install-prereqs  install rustup into ~/.cargo (no sudo; the toolchain comes from
#                      rust-toolchain.toml) and, with --glibc, cargo-zigbuild + zig
#   --skip-build       package the binary from the last build
#   --glibc <ver>      build with cargo-zigbuild for x86_64-unknown-linux-gnu.<ver>
#                      (e.g. 2.31) so the AppImage runs on older distributions
#   --version <ver>    package version (default: version of the `rustomium` package)
#   --notices <file>   use a pre-generated THIRD-PARTY-NOTICES.txt instead of running
#                      `cargo xtask notices --target x86_64-unknown-linux-gnu`
#
# Sources are read in place (e.g. /mnt/d/... under WSL); build output goes to
# CARGO_TARGET_DIR (default ~/.cache/rustomium/target, on the Linux file system
# for speed). Downloads (cached in target/tools/): appimagetool and the AppImage
# type-2 runtime from their official GitHub releases, zig from ziglang.org.
# Output: target/package/rustOmium-<ver>-x86_64.AppImage
set -euo pipefail

APPIMAGETOOL_VERSION=1.9.1
APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/${APPIMAGETOOL_VERSION}/appimagetool-x86_64.AppImage"
RUNTIME_URL="https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-x86_64"
ZIG_VERSION=0.14.1
ZIG_URL="https://ziglang.org/download/${ZIG_VERSION}/zig-x86_64-linux-${ZIG_VERSION}.tar.xz"
TRIPLE=x86_64-unknown-linux-gnu

INSTALL_PREREQS=0
SKIP_BUILD=0
GLIBC="2.31"  # default target glibc (wide compatibility); "--glibc native" uses the build distro's
VERSION=""
NOTICES=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --install-prereqs) INSTALL_PREREQS=1 ;;
    --skip-build) SKIP_BUILD=1 ;;
    --glibc) GLIBC="${2:?--glibc needs a version}"; shift ;;
    --version) VERSION="${2:?--version needs a value}"; shift ;;
    --notices) NOTICES="${2:?--notices needs a file}"; shift ;;
    -h|--help) sed -n '2,22p' "$0"; exit 0 ;;
    *) echo "build-appimage.sh: unknown option $1" >&2; exit 2 ;;
  esac
  shift
done
[[ "$GLIBC" == native ]] && GLIBC=""

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
TOOLS="$REPO/target/tools"
OUT="$REPO/target/package"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/.cache/rustomium/target}"
export ARCH=x86_64
step() { printf '\033[36m==> %s\033[0m\n' "$*"; }
die() { printf 'build-appimage.sh: %s\n' "$*" >&2; exit 1; }

[[ "$(uname -m)" == x86_64 ]] || die "only x86_64 hosts are supported"
# shellcheck disable=SC1091
[[ -f "$HOME/.cargo/env" ]] && . "$HOME/.cargo/env"
cd "$REPO"

download() { # url dest
  step "Downloading $1"
  curl --proto '=https' --tlsv1.2 -fsSL --retry 3 -o "$2.part" "$1"
  mv "$2.part" "$2"
  echo "    sha256 $(sha256sum "$2" | cut -d' ' -f1)  $2"
}

# --- prerequisites -----------------------------------------------------------
if ! command -v rustup >/dev/null 2>&1; then
  if [[ $INSTALL_PREREQS == 1 ]]; then
    step "Installing rustup into $HOME/.cargo (from https://sh.rustup.rs)"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs |
      sh -s -- -y --no-modify-path --profile minimal --default-toolchain none
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
  else
    die "rustup not found: re-run with --install-prereqs, or install it from https://rustup.rs"
  fi
fi
# Installs the toolchain pinned in rust-toolchain.toml if needed.
rustup toolchain install >/dev/null
step "$(rustc --version) (from rust-toolchain.toml)"
command -v cc >/dev/null || die "a C compiler (cc) is needed: sudo apt install build-essential"
# Audio output (cpal) links the system's libasound.so.2, present on every
# desktop distribution; building needs its headers.
pkg-config --exists alsa 2>/dev/null   || die "the ALSA development files are needed for audio output: sudo apt install libasound2-dev pkg-config"
command -v objdump >/dev/null || die "objdump is needed to check the binary: sudo apt install binutils"
# H.264/HEVC/AAC use the system's FFmpeg at run time (dlopen): nothing to build
# against, but say whether this machine can test them.
if ! ldconfig -p 2>/dev/null | grep -qE 'libavcodec\.so\.(58|59|60|61|62) '; then
  echo "    note: no FFmpeg libavcodec (58-62) here: the AppImage builds, but H.264/HEVC/AAC cannot be tested on this machine (sudo apt install ffmpeg)" >&2
fi

ZIG_DIR="$TOOLS/zig-x86_64-linux-$ZIG_VERSION"
if [[ -n "$GLIBC" ]]; then
  if ! command -v cargo-zigbuild >/dev/null; then
    [[ $INSTALL_PREREQS == 1 ]] ||
      die "--glibc needs cargo-zigbuild and zig: re-run with --install-prereqs (no sudo needed),
    or: cargo install --locked cargo-zigbuild, and put zig ($ZIG_URL) on PATH"
    step "Installing cargo-zigbuild (cargo install --locked)"
    cargo install --locked cargo-zigbuild
  fi
  if ! command -v zig >/dev/null; then
    if [[ ! -x "$ZIG_DIR/zig" ]]; then
      [[ $INSTALL_PREREQS == 1 ]] || die "zig not found: re-run with --install-prereqs or put zig on PATH"
      mkdir -p "$TOOLS"
      download "$ZIG_URL" "$TOOLS/zig.tar.xz"
      tar -xJf "$TOOLS/zig.tar.xz" -C "$TOOLS"
      rm -f "$TOOLS/zig.tar.xz"
    fi
    export PATH="$ZIG_DIR:$PATH"
  fi
  step "zig $(zig version), $(cargo-zigbuild --version 2>/dev/null | head -1)"
fi

if [[ -z "$VERSION" ]]; then
  # path+file:///…/apps/browser#rustomium@0.1.0 or …#0.1.0
  VERSION="$(cargo pkgid -p rustomium)"
  VERSION="${VERSION##*[#@]}"
fi
step "rustOmium $VERSION ($TRIPLE${GLIBC:+, glibc $GLIBC}), target dir $CARGO_TARGET_DIR"

# --- build -------------------------------------------------------------------
if [[ -n "$GLIBC" ]]; then
  BIN="$CARGO_TARGET_DIR/$TRIPLE/release/rustomium"
else
  BIN="$CARGO_TARGET_DIR/release/rustomium"
fi
# nasm assembles the AV1 (rav1d) and VP8/VP9 (libvpx) decoders' SIMD code.
FEATURES=()
if [[ -n "${NASM:-}" && -x "${NASM:-}" ]] || command -v nasm >/dev/null; then
  FEATURES=(--features media-asm)
else
  echo "    warning: nasm not found: the AV1 and VP8/VP9 decoders are built without SIMD (several times slower): sudo apt install nasm" >&2
fi
if [[ $SKIP_BUILD == 0 ]]; then
  if [[ -n "$GLIBC" ]]; then
    step "cargo zigbuild --release -p rustomium --locked ${FEATURES[*]} --target $TRIPLE.$GLIBC"
    cargo zigbuild --release -p rustomium --locked "${FEATURES[@]}" --target "$TRIPLE.$GLIBC"
  else
    step "cargo build --release -p rustomium --locked ${FEATURES[*]}"
    cargo build --release -p rustomium --locked "${FEATURES[@]}"
  fi
fi
[[ -x "$BIN" ]] || die "$BIN not found (build first or drop --skip-build)"
GLIBC_MIN="$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
step "binary needs glibc >= $GLIBC_MIN"
# Shared libraries the binary links against: only glibc's, libgcc and ALSA.
# Everything else (FFmpeg for H.264/HEVC/AAC, fontconfig, X11/Wayland, Vulkan,
# D-Bus) is loaded with dlopen when present, so the AppImage starts without it.
NEEDED="$(objdump -p "$BIN" | awk '/NEEDED/ {print $2}' | sort | tr '\n' ' ')"
echo "    links: $NEEDED"
for lib in $NEEDED; do
  case "$lib" in
    libc.so.*|libm.so.*|libdl.so.*|libpthread.so.*|librt.so.*|libgcc_s.so.*|ld-linux*|libasound.so.2) ;;
    *) die "unexpected link-time dependency $lib (load it with dlopen, or add it to the README's requirements)" ;;
  esac
done

# --- AppDir ------------------------------------------------------------------
WORK="$CARGO_TARGET_DIR/appimage"
APPDIR="$WORK/rustOmium.AppDir"
step "Creating $APPDIR"
rm -rf "$APPDIR"
mkdir -p "$APPDIR/usr/bin" "$APPDIR/usr/share/applications" "$APPDIR/usr/share/metainfo" \
  "$APPDIR/usr/share/icons/hicolor/scalable/apps" "$APPDIR/usr/share/doc/rustomium"
install -m 755 "$BIN" "$APPDIR/usr/bin/rustomium"
strip --strip-debug "$APPDIR/usr/bin/rustomium" 2>/dev/null || true
cat > "$APPDIR/AppRun" <<'EOF'
#!/bin/sh
# Renderer and network processes re-execute /proc/self/exe, which stays valid
# inside the mounted (or extracted) AppImage.
HERE="$(dirname "$(readlink -f "$0")")"
exec "$HERE/usr/bin/rustomium" "$@"
EOF
chmod 755 "$APPDIR/AppRun"
install -m 644 packaging/linux/rustomium.desktop "$APPDIR/rustomium.desktop"
install -m 644 packaging/linux/rustomium.desktop "$APPDIR/usr/share/applications/rustomium.desktop"
for size in 16 24 32 48 64 128 256 512; do
  mkdir -p "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps"
  install -m 644 "resources/icons/rustomium-$size.png" \
    "$APPDIR/usr/share/icons/hicolor/${size}x${size}/apps/rustomium.png"
done
install -m 644 resources/icons/rustomium.svg "$APPDIR/usr/share/icons/hicolor/scalable/apps/rustomium.svg"
install -m 644 resources/icons/rustomium-256.png "$APPDIR/rustomium.png"
ln -sf rustomium.png "$APPDIR/.DirIcon"
sed -e "s/@VERSION@/$VERSION/" -e "s/@DATE@/$(date -u +%Y-%m-%d)/" packaging/linux/rustomium.appdata.xml \
  > "$APPDIR/usr/share/metainfo/rustomium.appdata.xml"
DOC="$APPDIR/usr/share/doc/rustomium"
install -m 644 LICENSE-MIT LICENSE-APACHE "$DOC/"
sed -e "s/@VERSION@/$VERSION/g" -e "s/@GLIBC@/$GLIBC_MIN/g" packaging/linux/README.txt > "$DOC/README.txt"
if [[ -n "$NOTICES" ]]; then
  install -m 644 "$NOTICES" "$DOC/THIRD-PARTY-NOTICES.txt"
else
  step "Generating third-party notices (cargo xtask notices)"
  cargo xtask notices --target "$TRIPLE" --out "$DOC/THIRD-PARTY-NOTICES.txt"
fi
# Also at the top of the AppDir, where `--appimage-extract` users look first.
for f in LICENSE-MIT LICENSE-APACHE THIRD-PARTY-NOTICES.txt README.txt; do
  ln -sf "usr/share/doc/rustomium/$f" "$APPDIR/$f"
done

if command -v desktop-file-validate >/dev/null; then
  desktop-file-validate "$APPDIR/rustomium.desktop"
fi
if command -v appstreamcli >/dev/null; then
  appstreamcli validate --no-net "$APPDIR/usr/share/metainfo/rustomium.appdata.xml"
else
  echo "    (appstreamcli not found: AppStream metadata not validated; sudo apt install appstream)"
fi

# --- appimagetool -------------------------------------------------------------
mkdir -p "$TOOLS"
TOOL="$TOOLS/appimagetool-$APPIMAGETOOL_VERSION-x86_64.AppImage"
RUNTIME="$TOOLS/runtime-x86_64"
[[ -f "$TOOL" ]] || download "$APPIMAGETOOL_URL" "$TOOL"
[[ -f "$RUNTIME" ]] || download "$RUNTIME_URL" "$RUNTIME"
chmod +x "$TOOL"
file -L "$TOOL" | grep -q 'ELF 64-bit' || die "$TOOL is not an x86_64 executable"
# appimagetool works in the AppDir's parent; build on the Linux file system,
# then copy the result next to the other packages.
mkdir -p "$OUT"
NAME="rustOmium-$VERSION-x86_64.AppImage"
rm -f "$WORK/$NAME"
step "appimagetool $APPIMAGETOOL_VERSION -> $OUT/$NAME"
# No FUSE in WSL/containers: run appimagetool extracted.
(cd "$WORK" && "$TOOL" --appimage-extract-and-run --no-appstream --runtime-file "$RUNTIME" \
  "$APPDIR" "$WORK/$NAME")
install -m 755 "$WORK/$NAME" "$OUT/$NAME"
step "Done"
echo "    $OUT/$NAME  $(stat -c %s "$OUT/$NAME") bytes  sha256 $(sha256sum "$OUT/$NAME" | cut -d' ' -f1)"
echo "    requires glibc >= $GLIBC_MIN (x86_64)"

#!/usr/bin/env bash
# Build a release binary and package it as an AppImage under dist/.
#
# Requirements: a working Rust toolchain (cargo). On first use the script
# downloads appimagetool into ${XDG_CACHE_HOME:-$HOME/.cache}/lazymediatools.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

APP_NAME="LazyMediaTools"
APP_ID="dev.asadn.LazyMediaTools"
ARCH="x86_64"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)"
if [[ -z "$VERSION" ]]; then
    echo "error: could not read the package version from Cargo.toml" >&2
    exit 1
fi

DIST_DIR="$ROOT/dist"
BUILD_DIR="$ROOT/target/appimage"
APPDIR="$BUILD_DIR/$APP_NAME.AppDir"
OUTPUT="$DIST_DIR/$APP_NAME-$VERSION-$ARCH.AppImage"

CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/lazymediatools"
APPIMAGETOOL="$CACHE_DIR/appimagetool-$ARCH.AppImage"
APPIMAGETOOL_URL="https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-$ARCH.AppImage"

echo "==> Building release binary (v$VERSION)"
cargo build --release --locked

if [[ ! -x "$APPIMAGETOOL" ]]; then
    echo "==> Downloading appimagetool into $CACHE_DIR"
    mkdir -p "$CACHE_DIR"
    if command -v curl >/dev/null 2>&1; then
        curl -fL --retry 3 -o "$APPIMAGETOOL" "$APPIMAGETOOL_URL"
    elif command -v wget >/dev/null 2>&1; then
        wget -O "$APPIMAGETOOL" "$APPIMAGETOOL_URL"
    else
        echo "error: curl or wget is required to download appimagetool" >&2
        exit 1
    fi
    chmod +x "$APPIMAGETOOL"
fi

echo "==> Staging AppDir"
rm -rf "$APPDIR"
mkdir -p \
    "$APPDIR/usr/bin" \
    "$APPDIR/usr/share/applications" \
    "$APPDIR/usr/share/icons/hicolor/256x256/apps" \
    "$APPDIR/usr/share/metainfo" \
    "$APPDIR/usr/share/licenses/lazymediatools"

install -m 0755 "$ROOT/target/release/lazymediatools" "$APPDIR/usr/bin/lazymediatools"
install -m 0644 "$ROOT/assets/linux/$APP_ID.desktop" "$APPDIR/$APP_ID.desktop"
install -m 0644 "$ROOT/assets/linux/$APP_ID.desktop" "$APPDIR/usr/share/applications/$APP_ID.desktop"
install -m 0644 "$ROOT/assets/lazymediatools.png" "$APPDIR/usr/share/icons/hicolor/256x256/apps/$APP_ID.png"
ln -s "usr/share/icons/hicolor/256x256/apps/$APP_ID.png" "$APPDIR/$APP_ID.png"
install -m 0644 "$ROOT/assets/linux/$APP_ID.metainfo.xml" "$APPDIR/usr/share/metainfo/$APP_ID.metainfo.xml"
install -m 0644 "$ROOT/LICENSE" "$APPDIR/usr/share/licenses/lazymediatools/LICENSE"
ln -s "usr/bin/lazymediatools" "$APPDIR/AppRun"

mkdir -p "$DIST_DIR"
echo "==> Packaging $OUTPUT"
# Write beside the destination and rename into place so a running AppImage
# does not block the rebuild ("Text file busy").
TMP_OUTPUT="$OUTPUT.tmp"
rm -f "$TMP_OUTPUT"
# APPIMAGE_EXTRACT_AND_RUN lets appimagetool run without FUSE, which is handy
# on distributions that only ship libfuse3 (Arch, Fedora, ...).
ARCH="$ARCH" VERSION="$VERSION" APPIMAGE_EXTRACT_AND_RUN=1 \
    "$APPIMAGETOOL" "$APPDIR" "$TMP_OUTPUT"
mv -f "$TMP_OUTPUT" "$OUTPUT"

echo "==> Done: $OUTPUT"

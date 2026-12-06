#!/usr/bin/env bash
# Build the LinuxSCP Flatpak and pack it into one file that can be handed
# around and installed with `flatpak install`.
#
#   scripts/build-flatpak.sh
#
# Unlike the other packages this one compiles the program itself: inside the
# GNOME SDK, against the runtime the app will run on, from the crates pinned
# in build-aux/cargo-sources.json and without network access.
#
# Needs flatpak and flatpak-builder. The SDK, the runtime and the Rust
# extension are installed from Flathub into the user's Flatpak installation
# (a few GB the first time), and the Flathub remote is added there if it is
# not known yet. Nothing is installed system-wide, and the app itself is not
# installed: `flatpak install --user <the file>` does that.
#
# WORK_DIR  where the build happens (default: a fresh temporary directory,
#           removed afterwards). Name one to keep the build cache.
# OUT_DIR   where the bundle goes (default: target/flatpak)
#
# Output: OUT_DIR/linuxscp-<version>-<arch>.flatpak
set -euo pipefail
umask 022

cd "$(dirname "$0")/.."

APP_ID="io.github.theflyingjay.LinuxSCP"
FLATHUB="https://dl.flathub.org/repo/flathub.flatpakrepo"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(flatpak --default-arch)"
OUT_DIR="${OUT_DIR:-target/flatpak}"
mkdir -p "$OUT_DIR"
OUT="$(readlink -f "$OUT_DIR")/linuxscp-$VERSION-$ARCH.flatpak"

# The manifest takes this whole directory as its source, so the build must
# not happen inside it.
if [ -n "${WORK_DIR:-}" ]; then
    mkdir -p "$WORK_DIR"
    WORK="$(readlink -f "$WORK_DIR")"
else
    WORK="$(mktemp -d)"
    trap 'rm -rf "$WORK"' EXIT
fi

flatpak remote-add --user --if-not-exists flathub "$FLATHUB"

echo ">> Building the Flatpak for $ARCH"
flatpak-builder --user --install-deps-from=flathub --force-clean \
    --disable-rofiles-fuse --arch="$ARCH" \
    --state-dir="$WORK/state" --repo="$WORK/repo" \
    "$WORK/build" "build-aux/$APP_ID.json"

echo ">> Packing it into one file"
flatpak build-bundle --arch="$ARCH" --runtime-repo="$FLATHUB" \
    "$WORK/repo" "$OUT" "$APP_ID" master

echo
echo "Built: $OUT"
echo "Install with: flatpak install --user $OUT"

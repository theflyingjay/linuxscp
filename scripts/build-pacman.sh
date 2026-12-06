#!/usr/bin/env bash
# Build a pacman package for LinuxSCP (Arch Linux and its relatives) from
# the files scripts/stage.sh lays out. The PKGBUILD (packaging/arch) compiles
# nothing, so this runs where there is makepkg and no Rust: CI runs it in an
# Arch container, on the files staged by the build that also made the .deb.
#
#   scripts/build-pacman.sh [STAGE_DIR]
#
# STAGE_DIR  a directory filled by scripts/stage.sh (it holds usr/...).
#            Without it, the files are built and staged first.
# OUT_DIR    where the package goes (default: target/pacman)
#
# makepkg refuses to run as root; run this as an ordinary user.
#
# Output: OUT_DIR/linuxscp-<version>-1-x86_64.pkg.tar.zst
set -euo pipefail
umask 022

cd "$(dirname "$0")/.."

VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
STAGE="${1:-}"
[ -n "$STAGE" ] || STAGE="$(scripts/stage.sh)"
STAGE="$(readlink -f "$STAGE")"
if [ ! -x "$STAGE/usr/bin/linuxscp" ]; then
    echo "error: $STAGE does not hold staged files (no usr/bin/linuxscp)" >&2
    exit 1
fi
OUT_DIR="${OUT_DIR:-target/pacman}"
mkdir -p "$OUT_DIR"
OUT_DIR="$(readlink -f "$OUT_DIR")"

# makepkg wants the PKGBUILD in the directory it runs in.
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cp packaging/arch/PKGBUILD "$WORK/"
echo ">> Building the pacman package from $STAGE"
# --nodeps: nothing is compiled here, so what the app needs to run does not
# have to be installed where the package is put together.
( cd "$WORK" && LINUXSCP_VERSION="$VERSION" LINUXSCP_STAGE="$STAGE" \
    PKGDEST="$OUT_DIR" PKGEXT=".pkg.tar.zst" makepkg --nodeps --force )

echo
echo "Built: $OUT_DIR/linuxscp-$VERSION-1-x86_64.pkg.tar.zst"
echo "Install with: sudo pacman -U <file>"

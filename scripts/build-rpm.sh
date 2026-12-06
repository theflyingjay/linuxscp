#!/usr/bin/env bash
# Build an .rpm for LinuxSCP from the files scripts/stage.sh lays out. The
# spec (packaging/rpm/linuxscp.spec) compiles nothing, so this runs where
# there is rpmbuild and no Rust: CI runs it in a Fedora container, on the
# files staged by the build that also made the .deb.
#
#   scripts/build-rpm.sh [STAGE_DIR]
#
# STAGE_DIR  a directory filled by scripts/stage.sh (it holds usr/...).
#            Without it, the files are built and staged first.
# OUT_DIR    where the package goes (default: target/rpm)
#
# Output: OUT_DIR/linuxscp-<version>-1.<arch>.rpm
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
OUT_DIR="${OUT_DIR:-target/rpm}"

TOP="$(mktemp -d)"
trap 'rm -rf "$TOP"' EXIT
echo ">> Building the .rpm from $STAGE"
rpmbuild -bb packaging/rpm/linuxscp.spec \
    --define "_topdir $TOP" \
    --define "linuxscp_version $VERSION" \
    --define "linuxscp_stage $STAGE" \
    --define "linuxscp_license $PWD/LICENSE"

mkdir -p "$OUT_DIR"
cp "$TOP"/RPMS/*/linuxscp-"$VERSION"-1.*.rpm "$OUT_DIR/"
echo
for rpm in "$OUT_DIR"/linuxscp-"$VERSION"-1.*.rpm; do
    echo "Built: $rpm"
done
echo "Install with: sudo dnf install ./<file>   (openSUSE: sudo zypper install --allow-unsigned-rpm ./<file>)"

#!/usr/bin/env bash
# Treat a LinuxSCP disk image the way a Mac treats a download: mark it as
# coming from the internet, ask macOS whether it may be opened, open it,
# and start the app from it (scripts/test-macos-app.sh).
#
#   scripts/test-macos-download.sh DISK_IMAGE.dmg [VERSION]
#
# For a disk image that is signed and notarized. One that is not is
# refused by macOS, which is what this is here to find out.
#
# HIDE_HOMEBREW=1 is passed on to scripts/test-macos-app.sh.
set -euo pipefail

DMG="${1:?usage: $0 DISK_IMAGE.dmg [VERSION]}"
VERSION="${2:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
[ -f "$DMG" ] || { echo "test-macos-download: $DMG not found" >&2; exit 2; }

MOUNT="$(mktemp -d)"
cleanup() {
    hdiutil detach "$MOUNT" -quiet 2>/dev/null || true
    rmdir "$MOUNT" 2>/dev/null || true
}
trap cleanup EXIT

echo ">> As a browser leaves it: marked as downloaded"
# The mark a browser puts on a download. With it, macOS checks the file
# before it lets anything in it run.
xattr -w com.apple.quarantine "0083;$(printf '%x' "$(date +%s)");Safari;$(uuidgen)" "$DMG"
xattr -p com.apple.quarantine "$DMG"

echo ">> Does macOS accept the disk image?"
spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"
xcrun stapler validate "$DMG"

echo ">> Open it"
hdiutil attach "$DMG" -nobrowse -readonly -mountpoint "$MOUNT" -quiet
ls "$MOUNT"
APP="$MOUNT/LinuxSCP.app"
[ -d "$APP" ] || { echo "test-macos-download: no LinuxSCP.app in the disk image" >&2; exit 1; }

echo ">> Does macOS accept the app?"
codesign --verify --deep --strict --verbose=2 "$APP"
spctl --assess --type execute --verbose=2 "$APP"

echo ">> Start it from the disk image"
"$HERE/test-macos-app.sh" "$APP" "$VERSION"

echo "test-macos-download: passed: macOS accepts $(basename "$DMG"), and the app in it starts"

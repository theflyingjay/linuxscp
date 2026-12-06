#!/usr/bin/env bash
# Have Apple notarize a signed LinuxSCP disk image, attach the result to
# it, and check that a Mac will open it.
#
#   scripts/notarize-macos.sh LinuxSCP-<version>-<arch>.dmg
#
# The disk image must be signed with a Developer ID certificate
# (SIGN_IDENTITY in scripts/build-macos-app.sh). Notarization is Apple
# scanning it and recording that it did; without that, a Mac refuses to
# open a download. It takes a few minutes.
#
# From the environment, none of which is printed:
#   APPLE_ID            the Apple account of the developer
#   APPLE_TEAM_ID       the team the certificate belongs to
#   APPLE_APP_PASSWORD  an app-specific password of that account
set -euo pipefail

DMG="${1:?usage: $0 DISK_IMAGE.dmg}"
[ -f "$DMG" ] || { echo "notarize: $DMG not found" >&2; exit 2; }
for name in APPLE_ID APPLE_TEAM_ID APPLE_APP_PASSWORD; do
    if [ -z "${!name:-}" ]; then
        echo "notarize: $name is not set" >&2
        exit 2
    fi
done

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo ">> Sending $(basename "$DMG") to Apple"
STATUS=0
xcrun notarytool submit "$DMG" --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" \
    --password "$APPLE_APP_PASSWORD" --wait --timeout 30m \
    --output-format json >"$WORK/result.json" || STATUS=$?
ID="$(plutil -extract id raw "$WORK/result.json" 2>/dev/null || true)"
VERDICT="$(plutil -extract status raw "$WORK/result.json" 2>/dev/null || true)"
echo "   submission ${ID:-(none)}: ${VERDICT:-no answer}"
if [ "$STATUS" -ne 0 ] || [ "$VERDICT" != "Accepted" ]; then
    # Apple's own account of what it objects to.
    if [ -n "$ID" ]; then
        xcrun notarytool log "$ID" --apple-id "$APPLE_ID" --team-id "$APPLE_TEAM_ID" \
            --password "$APPLE_APP_PASSWORD" >&2 || true
    fi
    echo "notarize: Apple did not accept $(basename "$DMG")" >&2
    exit 1
fi

echo ">> Attaching Apple's ticket, so that a Mac needs no network to check it"
xcrun stapler staple "$DMG"
xcrun stapler validate "$DMG"

echo ">> What a Mac says about this download"
spctl --assess --type open --context context:primary-signature --verbose=2 "$DMG"

echo "notarize: $(basename "$DMG") is notarized"

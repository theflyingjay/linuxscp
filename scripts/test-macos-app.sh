#!/usr/bin/env bash
# Start a built LinuxSCP.app the way a Mac that has nothing installed would,
# and have it check itself (scripts/smoke-test.sh).
#
#   scripts/test-macos-app.sh APP [VERSION]
#
# APP      the application bundle, for instance target/macos/LinuxSCP.app
# VERSION  the version the app must report (default: any)
#
# The app is started in the bare environment the Finder gives an app, not
# the one of this shell, and has to find its helper, its translations, its
# sound and its icon inside the bundle.
#
# HIDE_HOMEBREW=1  move Homebrew out of the way for the duration, so that
#                  the app can only use the libraries and files inside it.
#                  The machine that built the app has all of them in
#                  Homebrew too, and would not notice one missing from the
#                  bundle. Needs sudo; meant for CI's throwaway Mac.
# SCREENSHOT=FILE  also start the app as a user would and save a picture of
#                  the screen with its window on it.
set -euo pipefail

APP="${1:?usage: $0 APP [VERSION]}"
VERSION="${2:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
[ -d "$APP/Contents/MacOS" ] || { echo "test-macos-app: $APP is not an application bundle" >&2; exit 2; }
APP="$(cd "$APP" && pwd)"
PROGRAM="$APP/Contents/MacOS/linuxscp"

BREW=""
restore_homebrew() {
    if [ -n "$BREW" ] && [ -d "$BREW.away" ]; then
        sudo mv "$BREW.away" "$BREW"
        echo "test-macos-app: Homebrew is back at $BREW"
    fi
}
trap restore_homebrew EXIT
if [ "${HIDE_HOMEBREW:-0}" = 1 ]; then
    BREW="$(brew --prefix)"
    sudo mv "$BREW" "$BREW.away"
    echo "test-macos-app: Homebrew is out of the way ($BREW.away)"
fi

# What an app started from the Finder has in its environment.
bare() {
    env -i HOME="$HOME" USER="$USER" LOGNAME="$USER" TMPDIR="${TMPDIR:-/tmp}" \
        PATH=/usr/bin:/bin:/usr/sbin:/sbin LINUXSCP_SPLASH_MS=0 "$@"
}

echo "test-macos-app: $APP"
/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' -c 'Print :LSMinimumSystemVersion' \
    "$APP/Contents/Info.plist" | paste -sd ' ' - | sed 's/^/test-macos-app: version and minimum macOS: /'

if [ -n "$VERSION" ]; then
    bare "$HERE/smoke-test.sh" --version "$VERSION" --prefix "$APP/Contents" "$PROGRAM"
else
    bare "$HERE/smoke-test.sh" --prefix "$APP/Contents" "$PROGRAM"
fi

if [ -n "${SCREENSHOT:-}" ]; then
    bare "$PROGRAM" >"$SCREENSHOT.log" 2>&1 &
    STARTED=$!
    sleep 10
    screencapture -x "$SCREENSHOT" || echo "test-macos-app: could not take a screenshot" >&2
    if kill -0 "$STARTED" 2>/dev/null; then
        echo "test-macos-app: the app was still running after 10 seconds; picture in $SCREENSHOT"
        kill "$STARTED"
        wait "$STARTED" 2>/dev/null || true
    else
        echo "test-macos-app: FAILED: the app did not stay up" >&2
        cat "$SCREENSHOT.log" >&2
        exit 1
    fi
fi

echo "test-macos-app: passed"

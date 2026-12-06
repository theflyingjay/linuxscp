#!/bin/sh
# Start an installed LinuxSCP off-screen and have it check itself: that it
# starts, shows its main window, and finds everything its package ships.
# This is what CI runs after installing each package on its distribution.
#
#   scripts/smoke-test.sh [--version X.Y.Z] [--prefix DIR] [COMMAND ...]
#
# --version  the version the app must report (default: any)
# --prefix   where the package's files must have been found (default: /usr).
#            A file found elsewhere, say in a source tree, is a failure.
# COMMAND    how to start the app (default: linuxscp). It is run with
#            LINUXSCP_SELF_CHECK=1 in its environment; a launcher that does
#            not pass the environment on has to set that itself, as in
#              flatpak run --env=LINUXSCP_SELF_CHECK=1 <app id>
#
# Uses the display it is given (DISPLAY or WAYLAND_DISPLAY). Without one it
# starts Xvfb, or GTK's own Broadway display where there is no Xvfb. Needs
# dbus-run-session unless a session bus is already there.
set -eu

VERSION=""
PREFIX="/usr"
while [ $# -gt 0 ]; do
    case "$1" in
        --version) VERSION="$2"; shift 2 ;;
        --prefix) PREFIX="$2"; shift 2 ;;
        --) shift; break ;;
        -*) echo "usage: $0 [--version X.Y.Z] [--prefix DIR] [COMMAND ...]" >&2; exit 2 ;;
        *) break ;;
    esac
done
[ $# -gt 0 ] || set -- linuxscp

WORK="$(mktemp -d)"
OUT="$WORK/stdout"
ERR="$WORK/stderr"
DISPLAY_PID=""
cleanup() {
    [ -z "$DISPLAY_PID" ] || kill "$DISPLAY_PID" 2>/dev/null || true
    rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
    echo "smoke-test: FAILED: $*" >&2
    echo "---- output of the app ----" >&2
    cat "$OUT" >&2 2>/dev/null || true
    echo "---- messages of the app ----" >&2
    cat "$ERR" >&2 2>/dev/null || true
    exit 1
}

if [ -z "${DISPLAY:-}" ] && [ -z "${WAYLAND_DISPLAY:-}" ]; then
    if command -v Xvfb >/dev/null 2>&1; then
        Xvfb :99 -screen 0 1280x800x24 -nolisten tcp >"$WORK/display" 2>&1 &
        DISPLAY_PID=$!
        export DISPLAY=:99 GDK_BACKEND=x11
        tries=0
        while [ ! -e /tmp/.X11-unix/X99 ]; do
            tries=$((tries + 1))
            [ "$tries" -le 100 ] || { cat "$WORK/display" >&2; echo "smoke-test: Xvfb did not start" >&2; exit 2; }
            sleep 0.1
        done
        echo "smoke-test: display: Xvfb"
    elif command -v gtk4-broadwayd >/dev/null 2>&1; then
        gtk4-broadwayd :5 >"$WORK/display" 2>&1 &
        DISPLAY_PID=$!
        export GDK_BACKEND=broadway BROADWAY_DISPLAY=:5
        sleep 2
        echo "smoke-test: display: GTK Broadway"
    else
        echo "smoke-test: no display, and neither Xvfb nor gtk4-broadwayd to start one" >&2
        exit 2
    fi
fi

# Software rendering and no accessibility bus: neither is there off-screen.
export GSK_RENDERER=cairo LIBGL_ALWAYS_SOFTWARE=1 GTK_A11Y=none NO_AT_BRIDGE=1
export LINUXSCP_SELF_CHECK=1

status=0
if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ]; then
    timeout 120 "$@" >"$OUT" 2>"$ERR" || status=$?
else
    command -v dbus-run-session >/dev/null 2>&1 || { echo "smoke-test: dbus-run-session not found" >&2; exit 2; }
    dbus-run-session -- timeout 120 "$@" >"$OUT" 2>"$ERR" || status=$?
fi

cat "$OUT"
[ "$status" -eq 0 ] || fail "the app exited with status $status"
grep -q '^self-check passed$' "$OUT" || fail "the app did not report a passed self-check"

reported="$(sed -n 's/^LinuxSCP \(.*\) self-check$/\1/p' "$OUT" | head -n 1)"
[ -n "$reported" ] || fail "the app did not say which version it is"
if [ -n "$VERSION" ] && [ "$reported" != "$VERSION" ]; then
    fail "the app is version $reported, expected $VERSION"
fi

# Everything the package ships must have been found where it installs.
grep -E '^ok +(askpass helper|translation [^:]+|completion sound|application icon): ' "$OUT" |
    sed -E 's/^ok +//' >"$WORK/found"
[ -s "$WORK/found" ] || fail "the app reported none of its packaged files"
while IFS= read -r line; do
    path="${line#*: }"
    case "$path" in
        "$PREFIX"/*) ;;
        *) fail "not found under $PREFIX: $line" ;;
    esac
done <"$WORK/found"

echo "smoke-test: passed (LinuxSCP $reported, packaged files under $PREFIX)"

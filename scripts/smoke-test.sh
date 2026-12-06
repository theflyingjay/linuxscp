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
# starts, whichever the system has: Xvfb, mutter as a headless Wayland
# compositor (RHEL 10 has no X server), or GTK's own Broadway display.
# Needs dbus-run-session unless a session bus is already there.
#
# On macOS there is nothing to start: the app draws on the screen of the
# session this runs in, and uses no session bus.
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
cleanup() {
    for pidfile in "$WORK"/*.pid; do
        [ -f "$pidfile" ] || continue
        pid="$(cat "$pidfile")"
        kill "$pid" 2>/dev/null || true
        # Gone before this returns, so that a display number is free again.
        tries=0
        while kill -0 "$pid" 2>/dev/null && [ "$tries" -lt 50 ]; do
            tries=$((tries + 1))
            sleep 0.1
        done
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

fail() {
    echo "smoke-test: FAILED: $*" >&2
    echo "---- output of the app ----" >&2
    cat "$OUT" >&2 2>/dev/null || true
    echo "---- messages of the app ----" >&2
    cat "$ERR" >&2 2>/dev/null || true
    if [ -s "$WORK/display" ]; then
        echo "---- messages of the display ----" >&2
        cat "$WORK/display" >&2
    fi
    exit 1
}

# Wayland sockets, and the app's own, live in the runtime directory.
if [ -z "${XDG_RUNTIME_DIR:-}" ]; then
    export XDG_RUNTIME_DIR="$WORK/runtime"
    mkdir -m 700 "$XDG_RUNTIME_DIR"
fi

# The display. Xvfb and Broadway can be started right here; a Wayland
# compositor wants the session bus, so it is started further down, inside it.
COMPOSITOR=""
MACOS=0
[ "$(uname -s)" != Darwin ] || MACOS=1
if [ "$MACOS" -eq 1 ]; then
    echo "smoke-test: display: the screen of this Mac"
elif [ -n "${DISPLAY:-}" ] || [ -n "${WAYLAND_DISPLAY:-}" ]; then
    echo "smoke-test: display: the one of this session"
elif command -v Xvfb >/dev/null 2>&1; then
    number=99
    while [ -e "/tmp/.X11-unix/X$number" ]; do
        number=$((number + 1))
    done
    Xvfb ":$number" -screen 0 1280x800x24 -nolisten tcp >"$WORK/display" 2>&1 &
    echo $! >"$WORK/xvfb.pid"
    export DISPLAY=":$number" GDK_BACKEND=x11
    tries=0
    while [ ! -e "/tmp/.X11-unix/X$number" ]; do
        tries=$((tries + 1))
        [ "$tries" -le 100 ] || { cat "$WORK/display" >&2; echo "smoke-test: Xvfb did not start" >&2; exit 2; }
        sleep 0.1
    done
    echo "smoke-test: display: Xvfb"
elif command -v mutter >/dev/null 2>&1; then
    COMPOSITOR=mutter
    echo "smoke-test: display: mutter, headless"
elif command -v gtk4-broadwayd >/dev/null 2>&1; then
    gtk4-broadwayd :5 >"$WORK/display" 2>&1 &
    echo $! >"$WORK/broadway.pid"
    export GDK_BACKEND=broadway BROADWAY_DISPLAY=:5
    sleep 2
    echo "smoke-test: display: GTK Broadway"
else
    echo "smoke-test: no display, and no Xvfb, mutter or gtk4-broadwayd to start one" >&2
    exit 2
fi

# Software rendering and no accessibility bus: neither is there off-screen.
export GSK_RENDERER=cairo LIBGL_ALWAYS_SOFTWARE=1 GTK_A11Y=none NO_AT_BRIDGE=1
export LINUXSCP_SELF_CHECK=1

# What runs inside the session bus: the compositor if one is needed, then
# the app.
cat >"$WORK/run" <<'EOF'
#!/bin/sh
set -eu
WORK="$1"; COMPOSITOR="$2"; shift 2
if [ "$COMPOSITOR" = mutter ]; then
    mutter --headless --wayland --no-x11 --virtual-monitor 1280x800 \
        --wayland-display smoke-test-0 >"$WORK/display" 2>&1 &
    echo $! >"$WORK/mutter.pid"
    tries=0
    while [ ! -e "$XDG_RUNTIME_DIR/smoke-test-0" ]; do
        tries=$((tries + 1))
        [ "$tries" -le 200 ] || { echo "smoke-test: mutter did not start" >&2; exit 2; }
        sleep 0.1
    done
    export WAYLAND_DISPLAY=smoke-test-0 GDK_BACKEND=wayland
fi
if command -v timeout >/dev/null 2>&1; then
    exec timeout 120 "$@"
fi
# macOS has no timeout. An alarm set before the app is started is kept by
# it, and ends it when the time is up.
exec perl -e 'alarm shift; exec @ARGV or die "cannot run $ARGV[0]: $!\n"' 120 "$@"
EOF
chmod +x "$WORK/run"

status=0
if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] || [ "$MACOS" -eq 1 ]; then
    "$WORK/run" "$WORK" "$COMPOSITOR" "$@" >"$OUT" 2>"$ERR" || status=$?
else
    command -v dbus-run-session >/dev/null 2>&1 || { echo "smoke-test: dbus-run-session not found" >&2; exit 2; }
    dbus-run-session -- "$WORK/run" "$WORK" "$COMPOSITOR" "$@" >"$OUT" 2>"$ERR" || status=$?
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

#!/bin/sh
# Install a LinuxSCP Flatpak bundle for the current user, with its runtime
# from Flathub as a user gets it, then start the app off-screen and have it
# check itself (scripts/smoke-test.sh), and finally remove it again.
#
#   scripts/test-flatpak.sh BUNDLE.flatpak [VERSION]
#
# VERSION  the version the installed app must report (default: any)
#
# Everything goes into the user's Flatpak installation (FLATPAK_USER_DIR,
# by default ~/.local/share/flatpak); nothing is installed system-wide. The
# runtime is left installed afterwards: other apps may be using it.
set -eu

BUNDLE="${1:?usage: $0 BUNDLE.flatpak [VERSION]}"
VERSION="${2:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
APP_ID="io.github.theflyingjay.LinuxSCP"
[ -f "$BUNDLE" ] || { echo "test-flatpak: $BUNDLE not found" >&2; exit 2; }

flatpak --version
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
flatpak install --user --noninteractive -y "$BUNDLE"
flatpak info --user "$APP_ID" | sed -n '1,12p'
echo "permissions:"
flatpak info --user --show-permissions "$APP_ID" | sed 's/^/  /'

# flatpak run does not hand its own environment to the app, so what the
# smoke test sets for an ordinary program is passed on explicitly here.
set -- flatpak run --user \
    --env=LINUXSCP_SELF_CHECK=1 --env=GSK_RENDERER=cairo \
    --env=LIBGL_ALWAYS_SOFTWARE=1 --env=GTK_A11Y=none --env=NO_AT_BRIDGE=1 \
    "$APP_ID"
if [ -n "$VERSION" ]; then
    "$HERE/smoke-test.sh" --version "$VERSION" --prefix /app "$@"
else
    "$HERE/smoke-test.sh" --prefix /app "$@"
fi

flatpak uninstall --user --noninteractive -y "$APP_ID"
if flatpak info --user "$APP_ID" >/dev/null 2>&1; then
    echo "test-flatpak: FAILED: $APP_ID is still installed after removal" >&2
    exit 1
fi

echo "test-flatpak: passed: $(basename "$BUNDLE") installs, starts and is removed again"

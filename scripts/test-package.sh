#!/bin/sh
# Install a LinuxSCP package the way a user would, with the package manager
# of the system this runs on, then start the app off-screen and have it
# check itself (scripts/smoke-test.sh), and finally remove it again.
#
#   scripts/test-package.sh PACKAGE_FILE [VERSION]
#
# PACKAGE_FILE  a .deb, an .rpm or a .pkg.tar.zst
# VERSION       the version the installed app must report (default: any)
#
# This installs and removes packages system-wide and needs root. It is meant
# for a throwaway container: CI runs it in one per distribution.
set -eu

PACKAGE="${1:?usage: $0 PACKAGE_FILE [VERSION]}"
VERSION="${2:-}"
HERE="$(cd "$(dirname "$0")" && pwd)"
# Package managers take a bare file name for the name of a package.
case "$PACKAGE" in
    /*) ;;
    *) PACKAGE="$(pwd)/$PACKAGE" ;;
esac
[ -f "$PACKAGE" ] || { echo "test-package: $PACKAGE not found" >&2; exit 2; }

if [ -r /etc/os-release ]; then
    # In a subshell: the file sets VERSION, among others.
    # shellcheck disable=SC1091
    echo "test-package: $(. /etc/os-release && echo "${PRETTY_NAME:-unknown system}"), $(uname -m)"
fi

# 1. Install the package, and after it what the test itself needs: a display
#    to start the app on (Xvfb where the system has it) and a session bus.
case "$PACKAGE" in
    *.deb)
        export DEBIAN_FRONTEND=noninteractive
        # The official Ubuntu container tells dpkg to leave out translations
        # and documentation. An Ubuntu installation does not.
        rm -f /etc/dpkg/dpkg.cfg.d/excludes
        apt-get update -q
        # Without the recommended packages: what the package declares as
        # needed has to be enough.
        apt-get install -y -q --no-install-recommends "$PACKAGE"
        apt-get install -y -q --no-install-recommends xvfb dbus-daemon
        remove() { apt-get remove -y -q linuxscp; }
        ;;
    *.rpm)
        if command -v dnf >/dev/null 2>&1; then
            dnf install -y --setopt=install_weak_deps=False "$PACKAGE"
            dnf install -y --setopt=install_weak_deps=False dbus-daemon
            # RHEL 10 and its rebuilds no longer have an X server. There the
            # app is started on mutter as a headless Wayland compositor,
            # which draws with Mesa's software renderer.
            dnf install -y --setopt=install_weak_deps=False xorg-x11-server-Xvfb ||
                dnf install -y --setopt=install_weak_deps=False mutter mesa-dri-drivers
            remove() { dnf remove -y linuxscp; }
        elif command -v zypper >/dev/null 2>&1; then
            zypper --non-interactive refresh
            # The package is not signed, which zypper wants to be told is fine.
            zypper --non-interactive install --no-recommends --allow-unsigned-rpm "$PACKAGE"
            # A font: GTK does not come up without one, the bare container
            # has none, and without the recommended packages nothing brings
            # one along. Every desktop has fonts.
            zypper --non-interactive install --no-recommends dbus-1-daemon dejavu-fonts
            zypper --non-interactive install --no-recommends xorg-x11-server-Xvfb
            remove() { zypper --non-interactive remove linuxscp; }
        else
            echo "test-package: neither dnf nor zypper here" >&2
            exit 2
        fi
        ;;
    *.pkg.tar.zst)
        # The official Arch container tells pacman to leave out translations
        # and documentation (NoExtract). An Arch installation does not.
        sed -i '/^NoExtract/d' /etc/pacman.conf
        pacman -Syu --noconfirm
        pacman -U --noconfirm "$PACKAGE"
        pacman -S --noconfirm --needed xorg-server-xvfb dbus
        remove() { pacman -R --noconfirm linuxscp; }
        ;;
    *)
        echo "test-package: do not know how to install $PACKAGE" >&2
        exit 2
        ;;
esac

# 2. What a desktop looks for besides the program itself.
for file in \
    /usr/bin/linuxscp \
    /usr/bin/linuxscp-askpass \
    /usr/share/applications/io.github.theflyingjay.LinuxSCP.desktop \
    /usr/share/metainfo/io.github.theflyingjay.LinuxSCP.metainfo.xml \
    /usr/share/icons/hicolor/256x256/apps/io.github.theflyingjay.LinuxSCP.png; do
    [ -f "$file" ] || { echo "test-package: FAILED: $file is not installed" >&2; exit 1; }
done

# 3. Start it.
if [ -n "$VERSION" ]; then
    "$HERE/smoke-test.sh" --version "$VERSION" linuxscp
else
    "$HERE/smoke-test.sh" linuxscp
fi

# 4. Remove it, and see that it is gone.
remove
for file in /usr/bin/linuxscp /usr/bin/linuxscp-askpass /usr/share/linuxscp \
    /usr/share/applications/io.github.theflyingjay.LinuxSCP.desktop; do
    [ ! -e "$file" ] || { echo "test-package: FAILED: $file is still there after removal" >&2; exit 1; }
done

echo "test-package: passed: $(basename "$PACKAGE") installs, starts and is removed again"

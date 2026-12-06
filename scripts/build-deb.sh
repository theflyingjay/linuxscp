#!/usr/bin/env bash
# Build a .deb for LinuxSCP without debhelper: stage the files with
# scripts/stage.sh (which compiles in release mode), add what Debian wants on
# top, compute dependencies, and call dpkg-deb.
#
#   scripts/build-deb.sh
#
# Output: target/deb/linuxscp_<version>_<arch>.deb
set -euo pipefail
# The modes of the packaged files must not depend on who runs this.
umask 022

cd "$(dirname "$0")/.."

PKG="linuxscp"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(dpkg --print-architecture)"
MAINTAINER="${DEB_MAINTAINER:-Jacob Petrosky <theflyingjay@gmail.com>}"

# The files every package format installs, under <stage>/usr.
FILES="$(scripts/stage.sh)"

# Resolve the real target directory (respects CARGO_TARGET_DIR and configs).
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps 2>/dev/null \
    | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
TARGET_DIR="${TARGET_DIR:-target}"

STAGE="$TARGET_DIR/deb/${PKG}_${VERSION}_${ARCH}"
OUT="$TARGET_DIR/deb/${PKG}_${VERSION}_${ARCH}.deb"

echo ">> Staging files in $STAGE"
rm -rf "$STAGE"
mkdir -p "$STAGE"
cp -a "$FILES/usr" "$STAGE/usr"

# Debian policy: copyright file, plus a changelog.
install -Dm644 LICENSE "$STAGE/usr/share/doc/$PKG/copyright"
{
    echo "$PKG ($VERSION) unstable; urgency=medium"
    echo
    echo "  * Release $VERSION."
    echo
    echo " -- ${MAINTAINER}  $(date -R)"
} | gzip -9n > /tmp/changelog.Debian.gz
install -Dm644 /tmp/changelog.Debian.gz "$STAGE/usr/share/doc/$PKG/changelog.Debian.gz"
rm -f /tmp/changelog.Debian.gz

# Dependencies: derive library deps from the binaries when possible, then add
# the runtime tools we shell out to.
DEPS="libgtk-4-1 (>= 4.6), libadwaita-1-0 (>= 1.2)"
if command -v dpkg-shlibdeps >/dev/null 2>&1; then
    echo ">> Computing library dependencies with dpkg-shlibdeps"
    SHLIB_TMP="$(mktemp -d)"
    mkdir -p "$SHLIB_TMP/debian"
    touch "$SHLIB_TMP/debian/control"
    BIN1="$(readlink -f "$STAGE/usr/bin/linuxscp")"
    BIN2="$(readlink -f "$STAGE/usr/bin/linuxscp-askpass")"
    if ( cd "$SHLIB_TMP" && dpkg-shlibdeps -O --ignore-missing-info \
            "$BIN1" "$BIN2" 2>/dev/null ) > "$SHLIB_TMP/out"; then
        COMPUTED="$(sed -n 's/^shlibs:Depends=//p' "$SHLIB_TMP/out")"
        [ -n "$COMPUTED" ] && DEPS="$COMPUTED"
    fi
    rm -rf "$SHLIB_TMP"
fi
DEPS="$DEPS, openssh-client"

INSTALLED_KB="$(du -ks "$STAGE" | cut -f1)"

echo ">> Writing control files"
mkdir -p "$STAGE/DEBIAN"
cat > "$STAGE/DEBIAN/control" <<EOF
Package: $PKG
Version: $VERSION
Architecture: $ARCH
Maintainer: $MAINTAINER
Installed-Size: $INSTALLED_KB
Depends: $DEPS
Section: net
Priority: optional
Homepage: https://github.com/theflyingjay/linuxscp
Description: Commander-style SFTP client for GNOME
 LinuxSCP is a native GTK4/libadwaita SFTP client with a dual-pane,
 keyboard-driven layout for people moving from Windows and WinSCP to Linux.
 It works directly with ~/.ssh/config by driving the system OpenSSH, supports
 sudo/su elevation for root file management, and offers resumable transfers.
EOF

# Refresh the icon cache and desktop database so the icon and launcher appear
# immediately after install/removal.
cat > "$STAGE/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "configure" ]; then
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q /usr/share/applications || true
    fi
fi
EOF

cat > "$STAGE/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    if command -v gtk-update-icon-cache >/dev/null 2>&1; then
        gtk-update-icon-cache -q -t -f /usr/share/icons/hicolor || true
    fi
    if command -v update-desktop-database >/dev/null 2>&1; then
        update-desktop-database -q /usr/share/applications || true
    fi
fi
EOF
chmod 755 "$STAGE/DEBIAN/postinst" "$STAGE/DEBIAN/postrm"

echo ">> Building package"
# Root-owned files inside the archive via the fakeroot mapping.
if command -v fakeroot >/dev/null 2>&1; then
    fakeroot dpkg-deb --build --root-owner-group "$STAGE" "$OUT"
else
    dpkg-deb --build --root-owner-group "$STAGE" "$OUT"
fi

echo
echo "Built: $OUT"
echo "Install with: sudo apt install $OUT   (or: sudo dpkg -i $OUT)"

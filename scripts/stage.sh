#!/usr/bin/env bash
# Build LinuxSCP in release mode and lay out the files a package installs
# under a staging root. Every package format (.deb, .rpm, pacman, Flatpak)
# is made from this one layout, so they cannot drift apart.
#
#   scripts/stage.sh [--no-build] [STAGE_DIR]      (default: target/stage)
#
# --no-build   use the release binaries that are already built
# PREFIX       where the files go under STAGE_DIR (default: /usr). The
#              Flatpak build installs straight into its own prefix:
#                PREFIX=/app scripts/stage.sh --no-build /
#
# Prints the staging root on stdout; everything else goes to stderr.
set -euo pipefail
# The modes of the staged files must not depend on who runs this.
umask 022

cd "$(dirname "$0")/.."

APP_ID="io.github.theflyingjay.LinuxSCP"
PREFIX="${PREFIX:-/usr}"
BUILD=1
STAGE=""
for arg in "$@"; do
    case "$arg" in
        --no-build) BUILD=0 ;;
        -*) echo "usage: $0 [--no-build] [STAGE_DIR]" >&2; exit 2 ;;
        *) STAGE="$arg" ;;
    esac
done

# Resolve the real target directory (respects CARGO_TARGET_DIR and configs).
TARGET_DIR="$(cargo metadata --format-version 1 --no-deps 2>/dev/null \
    | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
TARGET_DIR="${TARGET_DIR:-target}"
RELEASE="$TARGET_DIR/release"
STAGE="${STAGE:-$TARGET_DIR/stage}"

if [ "$BUILD" = 1 ]; then
    echo ">> Building release binaries" >&2
    cargo build --release --all >&2
fi
for bin in linuxscp linuxscp-askpass; do
    if [ ! -x "$RELEASE/$bin" ]; then
        echo "error: $RELEASE/$bin not found; build first or drop --no-build" >&2
        exit 1
    fi
done

echo ">> Verifying transparent app icons" >&2
for png in "data/$APP_ID.png" data/icons/hicolor/*/apps/"$APP_ID.png"; do
    # PNG IHDR byte 25 is the color type: 6 means truecolor with alpha.
    COLOR_TYPE="$(od -An -t u1 -j 25 -N 1 "$png" | tr -d ' ')"
    if [ "$COLOR_TYPE" != "6" ]; then
        echo "error: $png is not an RGBA PNG (PNG color type: $COLOR_TYPE)" >&2
        exit 1
    fi
done

echo ">> Validating AppStream metadata" >&2
if command -v appstreamcli >/dev/null 2>&1; then
    # --no-net: the GitHub URLs may not exist yet; that must not fail builds.
    appstreamcli validate --no-net "data/$APP_ID.metainfo.xml" >&2
else
    echo "   appstreamcli not found, skipping" >&2
fi

# Compiled translations need msgfmt; check before anything is staged.
if ! command -v msgfmt >/dev/null 2>&1; then
    echo "error: msgfmt not found; install gettext to build the translations" >&2
    exit 1
fi

ROOT="${STAGE%/}$PREFIX"
echo ">> Staging files in $ROOT" >&2
# A staging directory of our own starts out empty. Any other root (the
# Flatpak's /app, say) is only added to.
if [ "$STAGE" = "$TARGET_DIR/stage" ]; then
    rm -rf "$STAGE"
fi

# install MODE FILE DESTINATION, making the directories on the way. GNU's
# install has -D for that; the one on macOS does not.
put() {
    mkdir -p "$(dirname "$3")"
    install -m "$1" "$2" "$3"
}

put 755 "$RELEASE/linuxscp"         "$ROOT/bin/linuxscp"
put 755 "$RELEASE/linuxscp-askpass" "$ROOT/bin/linuxscp-askpass"
put 644 "data/$APP_ID.desktop"      "$ROOT/share/applications/$APP_ID.desktop"
put 644 "data/$APP_ID.metainfo.xml" "$ROOT/share/metainfo/$APP_ID.metainfo.xml"

# Ship every rendered icon size so the launcher, dock and window all look sharp.
for png in data/icons/hicolor/*/apps/"$APP_ID.png"; do
    dir="$(basename "$(dirname "$(dirname "$png")")")"
    put 644 "$png" "$ROOT/share/icons/hicolor/$dir/apps/$APP_ID.png"
done

# Transfer-completion sound.
put 644 data/sounds/success.mp3 "$ROOT/share/linuxscp/sounds/success.mp3"

# Compiled translations, one .mo per language under the locale dir.
for po in po/*.po; do
    [ -e "$po" ] || continue
    lang="$(basename "$po" .po)"
    mo="$TARGET_DIR/${lang}.mo"
    msgfmt --check -o "$mo" "$po"
    put 644 "$mo" "$ROOT/share/locale/$lang/LC_MESSAGES/linuxscp.mo"
done

echo "$STAGE"

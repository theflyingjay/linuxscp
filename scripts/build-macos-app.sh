#!/usr/bin/env bash
# Build LinuxSCP.app, the macOS application, and pack it into a disk image.
#
#   scripts/build-macos-app.sh
#
# The app is self-contained: GTK, libadwaita and every other library the
# program needs are inside it, with the icons and settings GTK looks for,
# so the Mac it runs on needs nothing installed. (See
# linuxscp/src/bundle.rs for the layout and how the program finds it.)
#
# Runs on macOS, with these from Homebrew:
#   gtk4 libadwaita adwaita-icon-theme gettext pkgconf dylibbundler
# The libraries come from there, so the app needs at least the macOS that
# Homebrew built them for: the version of the Mac this runs on.
#
# SIGN_IDENTITY  the certificate to sign with, by name, for instance
#                "Developer ID Application: Jane Doe (ABCDE12345)".
#                Default "-": an ad hoc signature, enough to run the app on
#                the Mac that built it. Any other Mac refuses to open it
#                as downloaded.
# OUT_DIR        where the results go (default: target/macos)
#
# Output: OUT_DIR/LinuxSCP.app, and the disk image:
#   OUT_DIR/LinuxSCP-<version>-<arch>.dmg           signed with a certificate
#   OUT_DIR/LinuxSCP-<version>-<arch>-unsigned.dmg  with the ad hoc signature
# A signed one still has to be notarized (scripts/notarize-macos.sh) before
# a Mac opens it without complaint. Only a disk image under the first name
# is ever attached to a release (scripts/release-files.sh).
set -euo pipefail
umask 022

cd "$(dirname "$0")/.."

if [ "$(uname -s)" != Darwin ]; then
    echo "error: this builds the macOS app and only runs on macOS" >&2
    exit 1
fi
for tool in brew dylibbundler pkg-config glib-compile-schemas gdk-pixbuf-query-loaders; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: $tool not found (see the list of Homebrew packages above)" >&2
        exit 1
    fi
done

APP_ID="io.github.theflyingjay.LinuxSCP"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
ARCH="$(uname -m)"
SIGN_IDENTITY="${SIGN_IDENTITY:--}"
BREW="$(brew --prefix)"

# The gettext crate links Homebrew's libintl, and stage.sh needs its msgfmt.
GETTEXT_DIR="$(brew --prefix gettext)"
export GETTEXT_DIR
PATH="$GETTEXT_DIR/bin:$PATH"

OUT_DIR="${OUT_DIR:-target/macos}"
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"
APP="$OUT_DIR/LinuxSCP.app"
CONTENTS="$APP/Contents"
RESOURCES="$CONTENTS/Resources"
FRAMEWORKS="$CONTENTS/Frameworks"
PIXBUF="lib/gdk-pixbuf-2.0/2.10.0"
rm -rf "$APP"
mkdir -p "$CONTENTS/MacOS" "$RESOURCES/share" "$RESOURCES/$PIXBUF/loaders" "$FRAMEWORKS"

echo ">> The program and its own files"
STAGE="$(scripts/stage.sh)"
cp "$STAGE/usr/bin/linuxscp" "$STAGE/usr/bin/linuxscp-askpass" "$CONTENTS/MacOS/"
# The desktop entry and the AppStream metadata are for Linux desktops.
for part in icons linuxscp locale; do
    cp -R "$STAGE/usr/share/$part" "$RESOURCES/share/"
done

echo ">> GTK's settings schemas"
mkdir -p "$RESOURCES/share/glib-2.0/schemas"
cp "$BREW"/share/glib-2.0/schemas/org.gtk.gtk4.*.gschema.xml "$RESOURCES/share/glib-2.0/schemas/"
glib-compile-schemas "$RESOURCES/share/glib-2.0/schemas"

echo ">> Icon themes"
# -L: Homebrew's share/ is links into its Cellar.
cp -RL "$BREW/share/icons/Adwaita" "$RESOURCES/share/icons/"
rm -rf "$RESOURCES/share/icons/Adwaita/cursors"
cp -L "$BREW/share/icons/hicolor/index.theme" "$RESOURCES/share/icons/hicolor/"

echo ">> Image loaders"
# gdk-pixbuf loads these as modules; the SVG one is what draws the icons.
# The list that tells it where they are is written from the originals,
# with their place in the bundle in the paths.
MODULES=()
SEEN=" "
for dir in "$BREW/$PIXBUF/loaders" "$(pkg-config --variable=gdk_pixbuf_moduledir gdk-pixbuf-2.0)"; do
    [ -d "$dir" ] || continue
    for module in "$dir"/*.so "$dir"/*.dylib; do
        [ -e "$module" ] || continue
        # Homebrew has some of them under two names; one copy is enough.
        REAL="$(realpath "$module")"
        case "$SEEN" in *" $REAL "*) continue ;; esac
        SEEN="$SEEN$REAL "
        [ -e "$RESOURCES/$PIXBUF/loaders/$(basename "$module")" ] && continue
        cp -L "$module" "$RESOURCES/$PIXBUF/loaders/"
        MODULES+=("$module")
    done
done
if [ "${#MODULES[@]}" -gt 0 ]; then
    gdk-pixbuf-query-loaders "${MODULES[@]}" \
        | sed -E "s#\"/.*/([^/\"]+\.(so|dylib))\"#\"@executable_path/../Resources/$PIXBUF/loaders/\1\"#" \
        > "$RESOURCES/$PIXBUF/loaders.cache"
else
    echo "   none found: gdk-pixbuf has its loaders built in" >&2
    : > "$RESOURCES/$PIXBUF/loaders.cache"
fi
echo "   $(grep -c '@executable_path' "$RESOURCES/$PIXBUF/loaders.cache" || true) loaders: $(cd "$RESOURCES/$PIXBUF/loaders" && echo *)"

echo ">> Libraries"
# Everything the program and the loaders link that is not part of macOS is
# copied into Frameworks, and the references are pointed there.
FIX=(-x "$CONTENTS/MacOS/linuxscp" -x "$CONTENTS/MacOS/linuxscp-askpass")
for module in "$RESOURCES/$PIXBUF/loaders"/*; do
    [ -e "$module" ] && FIX+=(-x "$module")
done
dylibbundler -b -of -cd "${FIX[@]}" -d "$FRAMEWORKS" \
    -p "@executable_path/../Frameworks/" -s "$BREW/lib" >"$OUT_DIR/dylibbundler.log" 2>&1 \
    || { tail -n 40 "$OUT_DIR/dylibbundler.log" >&2; exit 1; }
echo "   $(find "$FRAMEWORKS" -type f | wc -l | tr -d ' ') libraries, $(du -sh "$FRAMEWORKS" | cut -f1 | tr -d ' ')"

# Every program and library in the bundle.
binaries() {
    find "$CONTENTS/MacOS" "$FRAMEWORKS" "$RESOURCES/lib" -type f
}

echo ">> Nothing in the bundle may point outside it"
OUTSIDE=0
while IFS= read -r binary; do
    # First line of otool -L is the file itself; the rest are what it
    # loads, and for a library also the name it goes by itself.
    OWN_NAME="$(otool -D "$binary" | tail -n +2)"
    LEAKS="$(otool -L "$binary" | tail -n +2 | awk '{print $1}' \
        | grep -v -E '^(@executable_path|@rpath|@loader_path|/usr/lib/|/System/Library/)' \
        | grep -v -x -F "${OWN_NAME:-no name of its own}" || true)"
    if [ -n "$LEAKS" ]; then
        echo "error: $binary loads from outside the bundle:" >&2
        while IFS= read -r leak; do echo "    $leak" >&2; done <<<"$LEAKS"
        OUTSIDE=1
    fi
done < <(binaries)
[ "$OUTSIDE" -eq 0 ] || exit 1

echo ">> Info.plist and the icon"
# The newest "minimum macOS" among the binaries is the app's minimum.
MINIMUM_SYSTEM="$(binaries | while IFS= read -r binary; do
    vtool -show-build "$binary" 2>/dev/null | awk '$1 == "minos" {print $2}'
done | sort -t. -k1,1n -k2,2n | tail -n 1)"
MINIMUM_SYSTEM="${MINIMUM_SYSTEM:-$(sw_vers -productVersion | cut -d. -f1).0}"
sed -e "s/@VERSION@/$VERSION/g" -e "s/@MINIMUM_SYSTEM@/$MINIMUM_SYSTEM/g" \
    packaging/macos/Info.plist.in > "$CONTENTS/Info.plist"
plutil -lint "$CONTENTS/Info.plist"
echo "   version $VERSION, for macOS $MINIMUM_SYSTEM and newer, $ARCH"

ICONSET="$(mktemp -d)/LinuxSCP.iconset"
mkdir -p "$ICONSET"
icon() {
    cp "data/icons/hicolor/$1/apps/$APP_ID.png" "$ICONSET/icon_$2.png"
}
icon 16x16 16x16
icon 32x32 16x16@2x
icon 32x32 32x32
icon 64x64 32x32@2x
icon 128x128 128x128
icon 256x256 128x128@2x
icon 256x256 256x256
icon 512x512 256x256@2x
icon 512x512 512x512
sips -z 1024 1024 "data/$APP_ID.png" --out "$ICONSET/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$ICONSET" -o "$RESOURCES/LinuxSCP.icns"
rm -rf "$(dirname "$ICONSET")"

echo ">> Signing as: $SIGN_IDENTITY"
SIGN=(codesign --force --sign "$SIGN_IDENTITY")
if [ "$SIGN_IDENTITY" != "-" ]; then
    # What notarization asks for: a secure timestamp and the hardened runtime.
    SIGN+=(--timestamp --options runtime)
fi
# From the inside out: the libraries and modules, the helper, then the app.
find "$FRAMEWORKS" "$RESOURCES/lib" -type f -exec "${SIGN[@]}" {} + 2>&1 | grep -v 'replacing existing signature' || true
"${SIGN[@]}" "$CONTENTS/MacOS/linuxscp-askpass"
"${SIGN[@]}" "$APP"
codesign --verify --deep --strict "$APP"
echo "   the signature verifies"

echo ">> Disk image"
if [ "$SIGN_IDENTITY" = "-" ]; then
    DMG="$OUT_DIR/LinuxSCP-$VERSION-$ARCH-unsigned.dmg"
else
    DMG="$OUT_DIR/LinuxSCP-$VERSION-$ARCH.dmg"
fi
IMAGE_ROOT="$(mktemp -d)"
ditto "$APP" "$IMAGE_ROOT/LinuxSCP.app"
ln -s /Applications "$IMAGE_ROOT/Applications"
rm -f "$DMG"
# hdiutil now and then finds the folder "busy" on a machine that has just
# written it; it works on a later try.
for attempt in 1 2 3 4 5; do
    if hdiutil create -quiet -volname "LinuxSCP $VERSION" -srcfolder "$IMAGE_ROOT" \
        -fs HFS+ -format UDZO -ov "$DMG"; then
        break
    fi
    [ "$attempt" -lt 5 ] || { echo "error: hdiutil could not make the disk image" >&2; exit 1; }
    sleep 5
done
rm -rf "$IMAGE_ROOT"
if [ "$SIGN_IDENTITY" != "-" ]; then
    codesign --force --timestamp --sign "$SIGN_IDENTITY" "$DMG"
fi

echo
echo "Built: $APP ($(du -sh "$APP" | cut -f1 | tr -d ' '))"
echo "Built: $DMG ($(du -h "$DMG" | cut -f1 | tr -d ' '))"

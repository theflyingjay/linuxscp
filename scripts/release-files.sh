#!/usr/bin/env bash
# The files a LinuxSCP release carries, in one place.
#
#   scripts/release-files.sh collect ARTIFACTS_DIR OUT_DIR
#       Gather the packages CI built (anywhere under ARTIFACTS_DIR) into
#       OUT_DIR as they are attached to a release. Fails if one is missing.
#   scripts/release-files.sh check DIR
#       Check a set of release files, for instance one downloaded from a
#       release: every file is there, matches its checksum, and each copy
#       is the same as the file it is a copy of.
#   scripts/release-files.sh notes TAG [DIR]
#       Print the "Which file do I need?" part of the release notes. With
#       DIR, a set of release files, the files that are optional are
#       mentioned if they are in it.
#   scripts/release-files.sh list
#       Print the stable names, one per line.
#
# A release has, for every package:
#   - the package under its own name, which has the version in it;
#   - <that name>.sha256, its SHA-256 checksum;
#   - a copy under a name that is the same in every release. The website
#     and the README link to that one, so their links always lead to the
#     newest release:
#       https://github.com/theflyingjay/linuxscp/releases/latest/download/<name>
#
# The stable names are also what .github/workflows/install-tests.yml
# downloads when it tests a published release.
#
# The Mac disk image is optional: a release has it when it could be signed
# and notarized, which takes Apple credentials. A disk image without them
# has another name (see scripts/build-macos-app.sh) and is never part of a
# release.
set -euo pipefail

cd "$(dirname "$0")/.."

REPO_URL="https://github.com/theflyingjay/linuxscp"
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"

# stable name | name with the version
FILES=(
    "linuxscp_amd64.deb|linuxscp_${VERSION}_amd64.deb"
    "linuxscp_arm64.deb|linuxscp_${VERSION}_arm64.deb"
    "linuxscp_x86_64.rpm|linuxscp-${VERSION}-1.x86_64.rpm"
    "linuxscp_aarch64.rpm|linuxscp-${VERSION}-1.aarch64.rpm"
    "linuxscp_x86_64.pkg.tar.zst|linuxscp-${VERSION}-1-x86_64.pkg.tar.zst"
    "linuxscp_x86_64.flatpak|linuxscp-${VERSION}-x86_64.flatpak"
    "linuxscp_aarch64.flatpak|linuxscp-${VERSION}-aarch64.flatpak"
)
# Attached when they were built.
OPTIONAL=(
    "LinuxSCP_arm64.dmg|LinuxSCP-${VERSION}-arm64.dmg"
)
MAC_DMG="LinuxSCP-${VERSION}-arm64.dmg"

# True for the stable name of a file a release may be without.
is_optional() {
    local entry
    for entry in "${OPTIONAL[@]}"; do
        [ "${entry%%|*}" = "$1" ] && return 0
    done
    return 1
}

usage() {
    sed -n '2,/^set -euo/p' "$0" | sed -n 's/^# \{0,1\}//p' >&2
    exit 2
}

collect() {
    local from="$1" out="$2" entry stable versioned found required
    mkdir -p "$out"
    for entry in "${FILES[@]}" "${OPTIONAL[@]}"; do
        stable="${entry%%|*}"
        versioned="${entry##*|}"
        required=1
        is_optional "$stable" && required=0
        found="$(find "$from" -type f -name "$versioned")"
        if [ -z "$found" ] && [ "$required" -eq 0 ]; then
            echo "release-files: no $versioned was built; the release goes without it" >&2
            continue
        fi
        if [ -z "$found" ]; then
            echo "release-files: $versioned was not built (looked under $from)" >&2
            exit 1
        fi
        if [ "$(printf '%s\n' "$found" | wc -l)" -ne 1 ]; then
            echo "release-files: more than one $versioned under $from" >&2
            exit 1
        fi
        cp "$found" "$out/$versioned"
        cp "$found" "$out/$stable"
        (cd "$out" && sha256sum "$versioned" > "$versioned.sha256")
    done
    ls -l "$out" >&2
}

check() {
    local dir="$1" entry stable versioned failed=0
    for entry in "${FILES[@]}" "${OPTIONAL[@]}"; do
        stable="${entry%%|*}"
        versioned="${entry##*|}"
        # An optional file is either there with all that belongs to it, or
        # not there at all.
        if is_optional "$stable" && [ ! -e "$dir/$versioned" ] &&
            [ ! -e "$dir/$versioned.sha256" ] && [ ! -e "$dir/$stable" ]; then
            echo "--       $versioned is not part of this release"
            continue
        fi
        for file in "$versioned" "$versioned.sha256" "$stable"; do
            if [ ! -s "$dir/$file" ]; then
                echo "MISSING  $file"
                failed=1
            fi
        done
        [ -s "$dir/$versioned" ] && [ -s "$dir/$versioned.sha256" ] && [ -s "$dir/$stable" ] || continue
        if (cd "$dir" && sha256sum --check --status "$versioned.sha256"); then
            echo "ok       $versioned matches its checksum"
        else
            echo "WRONG    $versioned does not match $versioned.sha256"
            failed=1
        fi
        if cmp -s "$dir/$versioned" "$dir/$stable"; then
            echo "ok       $stable is the same file"
        else
            echo "WRONG    $stable differs from $versioned"
            failed=1
        fi
    done
    if [ "$failed" -ne 0 ]; then
        echo "release-files: the files in $dir are not a complete release" >&2
        exit 1
    fi
    echo "release-files: $dir holds every file of LinuxSCP $VERSION"
}

# The name with the version for a stable name.
versioned() {
    local entry
    for entry in "${FILES[@]}" "${OPTIONAL[@]}"; do
        if [ "${entry%%|*}" = "$1" ]; then
            printf '%s' "${entry##*|}"
            return
        fi
    done
    echo "release-files: no file is named $1" >&2
    exit 1
}

notes() {
    local tag="$1" dir="${2:-}" base mac=""
    base="$REPO_URL/releases/download/$tag"
    link() { printf '[%s](%s/%s)' "$2" "$base" "$(versioned "$1")"; }
    if [ -n "$dir" ] && [ -e "$dir/$MAC_DMG" ]; then
        mac="| macOS 15 or newer, on Apple Silicon (**beta**) | $(link LinuxSCP_arm64.dmg "Apple Silicon") | Open the disk image and drag LinuxSCP to Applications |"
    fi
    cat <<EOF
## Which file do I need?

| Your system | Download | Then, in the folder you downloaded it to |
| --- | --- | --- |
| Debian 13, Ubuntu 24.04, Linux Mint 22, and newer | $(link linuxscp_amd64.deb x86-64) · $(link linuxscp_arm64.deb ARM64) | \`sudo apt install ./$(versioned linuxscp_amd64.deb)\` |
| Fedora, RHEL 10, AlmaLinux 10, Rocky Linux 10 | $(link linuxscp_x86_64.rpm x86-64) · $(link linuxscp_aarch64.rpm ARM64) | \`sudo dnf install ./$(versioned linuxscp_x86_64.rpm)\` |
| openSUSE Tumbleweed | $(link linuxscp_x86_64.rpm x86-64) · $(link linuxscp_aarch64.rpm ARM64) | \`sudo zypper install --allow-unsigned-rpm ./$(versioned linuxscp_x86_64.rpm)\` |
| Arch Linux, Manjaro, EndeavourOS | $(link linuxscp_x86_64.pkg.tar.zst x86-64) | \`sudo pacman -U ./$(versioned linuxscp_x86_64.pkg.tar.zst)\` |
| Any other Linux | $(link linuxscp_x86_64.flatpak x86-64) · $(link linuxscp_aarch64.flatpak ARM64) | \`flatpak install --user ./$(versioned linuxscp_x86_64.flatpak)\` |
${mac:+$mac
}
Almost every desktop and laptop is **x86-64**. **ARM64** is for the Raspberry Pi and ARM laptops; the commands above name the x86-64 file, so use the name of the file you downloaded.

The Flatpak is the same app in a sandbox, with [a few differences]($REPO_URL#flatpak).

Under *Assets* below, each \`.sha256\` file is the checksum of the file it is named after. The files without a version in their name are the same packages again, under names that stay the same from release to release.
EOF
}

case "${1:-}" in
    collect) [ $# -eq 3 ] || usage; collect "$2" "$3" ;;
    check) [ $# -eq 2 ] || usage; check "$2" ;;
    notes) [ $# -eq 2 ] || [ $# -eq 3 ] || usage; notes "$2" "${3:-}" ;;
    list) for entry in "${FILES[@]}"; do echo "${entry%%|*}"; done ;;
    *) usage ;;
esac

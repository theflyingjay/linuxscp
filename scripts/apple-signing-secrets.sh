#!/usr/bin/env bash
# Give the Release workflow what it needs to sign and notarize the Mac app:
# turn a Developer ID certificate, its private key and the notarization
# login into the five secrets of the GitHub repository that
# .github/workflows/macos.yml reads.
#
#   scripts/apple-signing-secrets.sh [--dry-run]
#
# What it expects, and where (each can be given another place):
#   --key FILE           the private key the certificate request was made from
#                        (default: ~/.config/linuxscp-signing/developer-id.key)
#   --certificate FILE   the certificate Apple issued for it, as downloaded
#                        (default: developerID_application.cer in ~/Downloads
#                        or ~/Downloads/linuxscp-apple)
#   --notarization FILE  a file with the two lines
#                          APPLE_ID=<the Apple account's email>
#                          APP_PASSWORD=<an app-specific password of it>
#                        (default: ~/Downloads/linuxscp-apple/notarization.txt)
#   --repo OWNER/NAME    the repository (default: the one this checkout is of)
#
# It checks that the certificate is a Developer ID Application certificate
# and belongs to the key, packs both with Apple's intermediate certificate
# into a .p12 file under a password it makes up, and stores:
#   MACOS_CERTIFICATE_P12, MACOS_CERTIFICATE_PASSWORD,
#   APPLE_ID, APPLE_TEAM_ID, APPLE_APP_PASSWORD
# Nothing secret is printed, and nothing secret is passed on a command line.
#
# --dry-run  do all of it except storing the secrets, and say what would be
#            stored (names and sizes only).
#
# Needs openssl, curl, and gh signed in with access to the repository.
set -euo pipefail
umask 077

KEY="$HOME/.config/linuxscp-signing/developer-id.key"
CERTIFICATE=""
NOTARIZATION="$HOME/Downloads/linuxscp-apple/notarization.txt"
REPO=""
DRY_RUN=0
while [ $# -gt 0 ]; do
    case "$1" in
        --key) KEY="$2"; shift 2 ;;
        --certificate) CERTIFICATE="$2"; shift 2 ;;
        --notarization) NOTARIZATION="$2"; shift 2 ;;
        --repo) REPO="$2"; shift 2 ;;
        --dry-run) DRY_RUN=1; shift ;;
        *) sed -n '2,/^set -euo/p' "$0" | sed -n 's/^# \{0,1\}//p' >&2; exit 2 ;;
    esac
done

fail() {
    echo "apple-signing-secrets: $*" >&2
    exit 1
}

if [ -z "$CERTIFICATE" ]; then
    for candidate in "$HOME/Downloads/developerID_application.cer" \
        "$HOME/Downloads/linuxscp-apple/developerID_application.cer"; do
        if [ -f "$candidate" ]; then
            CERTIFICATE="$candidate"
            break
        fi
    done
fi
[ -n "$CERTIFICATE" ] && [ -f "$CERTIFICATE" ] ||
    fail "no certificate found. Download developerID_application.cer from Apple first (or name it with --certificate)."
[ -f "$KEY" ] || fail "the private key $KEY is not there"
[ -f "$NOTARIZATION" ] || fail "$NOTARIZATION is not there"

WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo ">> The certificate"
# Apple hands it out in binary form (DER); a copy as text is as good.
if ! openssl x509 -inform DER -in "$CERTIFICATE" -out "$WORK/certificate.pem" 2>/dev/null; then
    openssl x509 -inform PEM -in "$CERTIFICATE" -out "$WORK/certificate.pem" 2>/dev/null ||
        fail "$CERTIFICATE is not a certificate"
fi
SUBJECT="$(openssl x509 -in "$WORK/certificate.pem" -noout -subject -nameopt RFC2253)"
NAME="$(printf '%s\n' "$SUBJECT" | sed -n 's/.*CN=\([^,]*\).*/\1/p')"
TEAM_ID="$(printf '%s\n' "$SUBJECT" | sed -n 's/.*OU=\([^,]*\).*/\1/p')"
echo "   $NAME"
echo "   valid until $(openssl x509 -in "$WORK/certificate.pem" -noout -enddate | cut -d= -f2)"
case "$NAME" in
    "Developer ID Application: "*) ;;
    *) fail "this is not a Developer ID Application certificate. That is the kind a Mac accepts for a download." ;;
esac
[ -n "$TEAM_ID" ] || fail "the certificate does not name a team"
openssl x509 -in "$WORK/certificate.pem" -noout -checkend 0 >/dev/null ||
    fail "the certificate has expired"

echo ">> Does it belong to the key?"
openssl x509 -in "$WORK/certificate.pem" -noout -pubkey >"$WORK/certificate.pub"
openssl pkey -in "$KEY" -pubout >"$WORK/key.pub" 2>/dev/null || fail "$KEY is not a private key"
cmp -s "$WORK/certificate.pub" "$WORK/key.pub" ||
    fail "the certificate was not issued for this key. It has to come from the request made with $KEY."
echo "   yes"

echo ">> Apple's intermediate certificate, to go with it"
CHAIN=()
if curl -fsSL --max-time 30 -o "$WORK/intermediate.cer" \
    https://www.apple.com/certificateauthority/DeveloperIDG2CA.cer &&
    openssl x509 -inform DER -in "$WORK/intermediate.cer" -out "$WORK/intermediate.pem" 2>/dev/null &&
    openssl verify -partial_chain -CAfile "$WORK/intermediate.pem" "$WORK/certificate.pem" >/dev/null 2>&1; then
    CHAIN=(-certfile "$WORK/intermediate.pem")
    echo "   $(openssl x509 -in "$WORK/intermediate.pem" -noout -subject -nameopt RFC2253 | sed -n 's/.*CN=\([^,]*\).*/\1/p')"
else
    echo "   not fetched, or not the one that issued this certificate; going without. The Mac that signs has to know it then."
fi

echo ">> Both in one file, under a password made up for it"
# No line end in any of these files: what is in them is stored as it is.
openssl rand -hex 24 | tr -d '\n' >"$WORK/p12-password"
# The older way of locking a .p12, which every macOS can open.
openssl pkcs12 -export -inkey "$KEY" -in "$WORK/certificate.pem" "${CHAIN[@]}" \
    -name "$NAME" -keypbe PBE-SHA1-3DES -certpbe PBE-SHA1-3DES -macalg sha1 \
    -passout "file:$WORK/p12-password" -out "$WORK/certificate.p12"
openssl pkcs12 -in "$WORK/certificate.p12" -passin "file:$WORK/p12-password" -noout -legacy 2>/dev/null ||
    openssl pkcs12 -in "$WORK/certificate.p12" -passin "file:$WORK/p12-password" -noout ||
    fail "the .p12 file cannot be read back"
base64 -w 0 "$WORK/certificate.p12" >"$WORK/p12-base64"

echo ">> The notarization login"
value_of() {
    sed -n "s/^$1=//p" "$NOTARIZATION" | head -n 1 | tr -d '\r' | sed 's/^[[:space:]]*//; s/[[:space:]]*$//'
}
printf '%s' "$(value_of APPLE_ID)" >"$WORK/apple-id"
printf '%s' "$(value_of APP_PASSWORD)" >"$WORK/app-password"
[ -s "$WORK/apple-id" ] || fail "$NOTARIZATION has nothing after APPLE_ID="
[ -s "$WORK/app-password" ] || fail "$NOTARIZATION has nothing after APP_PASSWORD="
grep -q '@' "$WORK/apple-id" || fail "APPLE_ID in $NOTARIZATION does not look like an email address"
grep -q -E '^[a-z]{4}-[a-z]{4}-[a-z]{4}-[a-z]{4}$' "$WORK/app-password" ||
    echo "   note: the password does not look like an app-specific one (abcd-efgh-ijkl-mnop). Apple will say if it is wrong."
printf '%s' "$TEAM_ID" >"$WORK/team-id"
echo "   team $TEAM_ID"

store() {
    local name="$1" file="$2"
    if [ "$DRY_RUN" -eq 1 ]; then
        echo "   would store $name ($(wc -c <"$file" | tr -d ' ') bytes)"
    else
        gh secret set "$name" ${REPO:+--repo "$REPO"} <"$file"
    fi
}

echo ">> Storing the secrets${REPO:+ of $REPO}"
store MACOS_CERTIFICATE_P12 "$WORK/p12-base64"
store MACOS_CERTIFICATE_PASSWORD "$WORK/p12-password"
store APPLE_ID "$WORK/apple-id"
store APPLE_TEAM_ID "$WORK/team-id"
store APPLE_APP_PASSWORD "$WORK/app-password"

if [ "$DRY_RUN" -eq 1 ]; then
    echo "apple-signing-secrets: dry run, nothing was stored"
else
    echo "apple-signing-secrets: done. The next release is signed as \"$NAME\" and notarized."
fi

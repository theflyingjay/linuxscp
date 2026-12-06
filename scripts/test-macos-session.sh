#!/usr/bin/env bash
# A session with the macOS app, done by a script instead of a person: connect
# to this Mac's own test sshd, copy a file each way, edit a file on the
# server, and open a terminal, locally and on the server.
#
#   scripts/test-macos-session.sh APP SHOTS_DIR
#
# APP        the application bundle, for instance target/macos/LinuxSCP.app
# SHOTS_DIR  where the pictures of the screen go, one per step
#
# It clicks and types like a person would, at the places the app's layout
# puts things, and then checks each result where it can be checked for
# certain: on the disk and in the list of running programs.
#
# For CI's throwaway Mac only. It writes ~/.ssh/config and the app's
# settings, and refuses to run where either is already there. Needs:
#   - scripts/test-server.sh started
#   - cliclick (Homebrew), and permission for this shell to control the
#     computer and to record the screen, which CI's Mac has
set -euo pipefail

APP="${1:?usage: $0 APP SHOTS_DIR}"
SHOTS="${2:?usage: $0 APP SHOTS_DIR}"
APP="$(cd "$APP" && pwd)"
mkdir -p "$SHOTS"
SHOTS="$(cd "$SHOTS" && pwd)"

TD="${LINUXSCP_TEST_DIR:-/tmp/linuxscp-test}"
SETTINGS="$HOME/Library/Application Support/linuxscp/settings.json"
EDIT_CACHE="$HOME/Library/Caches/linuxscp/edit"
TERMINAL_SCRIPTS="$HOME/Library/Caches/linuxscp/terminal"
LOCAL="$TD/mac-local"
REMOTE="$TD/mac-remote"

for file in "$HOME/.ssh/config" "$SETTINGS"; do
    if [ -e "$file" ]; then
        echo "test-macos-session: $file exists. This is for a throwaway Mac and will not touch it." >&2
        exit 2
    fi
done
[ -f "$TD/home/.ssh/config" ] || { echo "test-macos-session: start scripts/test-server.sh first" >&2; exit 2; }
command -v cliclick >/dev/null 2>&1 || { echo "test-macos-session: cliclick not found" >&2; exit 2; }

step=0
shot() {
    step=$((step + 1))
    screencapture -x "$SHOTS/$(printf '%02d' "$step")-$1.png" || true
}
FAILED=0
ok() { echo "ok       $*"; }
bad() { echo "FAILED   $*"; FAILED=1; }
# wait_for SECONDS COMMAND...: true as soon as the command succeeds.
wait_for() {
    local tries=$(($1 * 2))
    shift
    while [ "$tries" -gt 0 ]; do
        if "$@" >/dev/null 2>&1; then return 0; fi
        tries=$((tries - 1))
        sleep 0.5
    done
    return 1
}

echo ">> A server to talk to, a site for it, and files on both sides"
mkdir -p "$HOME/.ssh" "$LOCAL" "$REMOTE" "$(dirname "$SETTINGS")"
chmod 700 "$HOME/.ssh"
cp "$TD/home/.ssh/config" "$HOME/.ssh/config"
head -c 2000000 /dev/urandom > "$LOCAL/a-two-megabytes.bin"
printf 'first line, written on the server\n' > "$REMOTE/note.txt"
cat > "$SETTINGS" <<EOF
{
  "sites": {
    "name": "",
    "folders": [],
    "sites": [
      { "name": "Mac test", "host": "testbox", "remote_dir": "$REMOTE" }
    ]
  },
  "local_start_dir": "$LOCAL"
}
EOF

echo ">> Start the app, as the Finder would"
# GDK_DEBUG=events: the app's log then says which keys and clicks reached
# it, for when a step below does not do what it should.
env -i HOME="$HOME" USER="$USER" LOGNAME="$USER" TMPDIR="${TMPDIR:-/tmp}" \
    PATH=/usr/bin:/bin:/usr/sbin:/sbin LINUXSCP_SPLASH_MS=0 GDK_DEBUG=events \
    "$APP/Contents/MacOS/linuxscp" > "$SHOTS/app.log" 2>&1 &
APP_PID=$!
cleanup() {
    kill "$APP_PID" 2>/dev/null || true
    pkill -x TextEdit 2>/dev/null || true
    pkill -x Terminal 2>/dev/null || true
}
trap cleanup EXIT
sleep 8
kill -0 "$APP_PID" 2>/dev/null || { cat "$SHOTS/app.log" >&2; echo "test-macos-session: the app did not start" >&2; exit 1; }

# The window to the top left corner, below the menu bar, so that its parts
# are at known places. X and Y are where its corner then is.
X=0
Y=30
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $APP_PID) to set position of window 1 to {$X, $Y}" \
    || echo "   could not move the window; carrying on where it is"
sleep 1
osascript -e "tell application \"System Events\" to tell (first process whose unix id is $APP_PID) to get {position, size} of window 1" || true
shot site-manager

# Places in the window, measured from its corner. They are for the size
# the window has on CI's Mac, whose screen is 1024 by 768: the window is
# then 1024 wide. Read off the pictures this script takes.
at() { echo "$((X + $1)),$((Y + $2))"; }
ROW_HEIGHT=20
SITE_ROW="$(at 438 185)"
LOCAL_FIRST="$(at 90 204)"
LOCAL_EMPTY="$(at 260 400)"
REMOTE_FIRST="$(at 600 204)"
REMOTE_SECOND="$(at 600 $((204 + ROW_HEIGHT)))"
REMOTE_EMPTY="$(at 780 400)"

# copy_to_other_pane OTHER_PANE CHECK...: copy the selected file to the
# other pane, and wait for CHECK to come true. F5 is the app's key for it.
# A function key from a script does not always arrive as one, so if
# nothing happens the script falls back to what else the app offers for
# the same thing: copy, then paste into the other pane. Says which it was.
copy_to_other_pane() {
    local other="$1"
    shift
    cliclick kp:f5
    if wait_for 8 "$@"; then echo "F5"; return 0; fi
    osascript -e 'tell application "System Events" to key code 96' || true
    if wait_for 8 "$@"; then echo "F5, sent by System Events"; return 0; fi
    cliclick kd:cmd t:c ku:cmd
    sleep 0.5
    cliclick "c:$other"
    sleep 0.5
    cliclick kd:cmd t:v ku:cmd
    if wait_for 15 "$@"; then echo "copy and paste (a scripted F5 did not arrive)"; return 0; fi
    return 1
}

echo ">> Connect: double-click the saved site"
cliclick "dc:$SITE_ROW"
if wait_for 20 pgrep -f 'ssh .*testbox'; then
    ok "connected: ssh to the test server is running"
else
    bad "no ssh to the test server after the double-click on the site"
fi
sleep 2
shot connected

echo ">> Upload: select the local file, F5"
cliclick "c:$LOCAL_FIRST"
sleep 0.5
if HOW="$(copy_to_other_pane "$REMOTE_EMPTY" cmp "$LOCAL/a-two-megabytes.bin" "$REMOTE/a-two-megabytes.bin")"; then
    ok "upload: the file on the server is byte-identical (by $HOW)"
else
    bad "upload: $REMOTE/a-two-megabytes.bin is missing or differs"
fi
sleep 1
shot uploaded

echo ">> Download: select note.txt on the server, F5"
# After the upload the server's list is: a-two-megabytes.bin, note.txt.
cliclick "c:$REMOTE_SECOND"
sleep 0.5
if HOW="$(copy_to_other_pane "$LOCAL_EMPTY" cmp "$REMOTE/note.txt" "$LOCAL/note.txt")"; then
    ok "download: the local copy is byte-identical (by $HOW)"
else
    bad "download: $LOCAL/note.txt is missing or differs"
fi
sleep 1
shot downloaded

echo ">> Edit: double-click note.txt on the server"
cliclick "dc:$REMOTE_SECOND"
if wait_for 20 pgrep -x TextEdit; then
    ok "edit: the text editor (TextEdit) was started"
else
    bad "edit: no text editor appeared"
fi
sleep 2
shot editor
COPY="$(find "$EDIT_CACHE" -name note.txt 2>/dev/null | head -n 1)"
if [ -n "$COPY" ]; then
    ok "edit: the copy being edited is $COPY"
    # A save the way some editors do it: writing into the file.
    printf 'second line, saved in place\n' >> "$COPY"
    if wait_for 20 grep -q 'saved in place' "$REMOTE/note.txt"; then
        ok "edit: a save written into the file arrived on the server"
    else
        bad "edit: a save written into the file did not arrive on the server"
    fi
    # And the way others do it: a new file moved over the old one.
    { cat "$COPY"; printf 'third line, saved by replacing the file\n'; } > "$COPY.new"
    mv "$COPY.new" "$COPY"
    if wait_for 20 grep -q 'saved by replacing the file' "$REMOTE/note.txt"; then
        ok "edit: a save that replaced the file arrived on the server"
    else
        bad "edit: a save that replaced the file did not arrive on the server"
    fi
else
    bad "edit: no copy of note.txt under $EDIT_CACHE"
fi
pkill -x TextEdit 2>/dev/null || true
sleep 1
shot edited

echo ">> Terminal, local: Command+T with the local pane active"
osascript -e "tell application \"System Events\" to set frontmost of (first process whose unix id is $APP_PID) to true" || true
sleep 1
cliclick "c:$LOCAL_FIRST"
sleep 0.5
cliclick kd:cmd t:t ku:cmd
if wait_for 20 pgrep -x Terminal; then
    ok "terminal: Terminal was started for the local folder"
else
    bad "terminal: Terminal did not start for the local folder"
fi
sleep 3
shot terminal-local

echo ">> Terminal, remote: Command+T with the server's pane active"
osascript -e "tell application \"System Events\" to set frontmost of (first process whose unix id is $APP_PID) to true" || true
sleep 1
cliclick "c:$REMOTE_FIRST"
sleep 0.5
cliclick kd:cmd t:t ku:cmd
# Terminal is handed a script that logs in with ssh. The script removes
# itself when it runs, and its ssh asks for a terminal on the server (-t).
if wait_for 20 pgrep -f 'ssh .* -t testbox'; then
    ok "terminal: an ssh login to the server is running in Terminal"
else
    bad "terminal: no ssh login to the server was started"
fi
if wait_for 10 sh -c "! ls \"$TERMINAL_SCRIPTS\"/*.command"; then
    ok "terminal: the script handed to Terminal has run and removed itself"
else
    bad "terminal: the script handed to Terminal is still there: $(find "$TERMINAL_SCRIPTS" -name '*.command' 2>/dev/null | tr '\n' ' ')"
fi
sleep 2
shot terminal-remote

echo "---- keys that reached the app ----"
grep -i -E 'key (press|release)' "$SHOTS/app.log" | head -n 60 || true
echo "---- messages of the app, without its record of events ----"
grep -v -E '^(Gdk-Message|\(linuxscp:[0-9]+\): Gdk-Message)' "$SHOTS/app.log" | head -n 60 || true
if [ "$FAILED" -ne 0 ]; then
    echo "test-macos-session: FAILED (pictures of every step are in $SHOTS)" >&2
    exit 1
fi
echo "test-macos-session: passed"

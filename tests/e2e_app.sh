#!/usr/bin/env bash
# End-to-end test of the packaged desktop app (macOS and Linux): the real app
# hosts the team (its own coordinator + Bonjour advert) and lends this machine
# through its built-in engine. A CLI "teammate" sends it work.
#   tests/e2e_app.sh   (builds the app first if it is missing)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
if [ "$(uname)" = Darwin ]; then
  MAC=1; APP="$ROOT/target/release/bundle/macos/Idlehands.app"; EXE="$APP/Contents/MacOS/idlehands-desktop"
  [ -d "$APP" ] || (cd "$ROOT/apps/desktop" && npx tauri build --bundles app >/dev/null) || exit 1
else
  MAC=0; EXE="$ROOT/target/release/idlehands-desktop"
  [ -x "$EXE" ] || (cd "$ROOT/apps/desktop" && npx tauri build --bundles deb >/dev/null) || exit 1
  # One virtual display and one session bus for every launch (single-instance uses D-Bus).
  Xvfb :97 -screen 0 1280x800x24 >/dev/null 2>&1 & export DISPLAY=:97
  eval "$(dbus-launch --sh-syntax)"
fi
GUI_ENV="DISPLAY=${DISPLAY:-} DBUS_SESSION_BUS_ADDRESS=${DBUS_SESSION_BUS_ADDRESS:-} XDG_RUNTIME_DIR=${XDG_RUNTIME_DIR:-/tmp}"
cargo build -q --release --manifest-path "$ROOT/Cargo.toml" -p idlehands -p idlehands-server || exit 1
BIN="$ROOT/target/release"
T="$(mktemp -d)"; PORT=$((20000 + RANDOM % 20000)); URL="http://127.0.0.1:$PORT"
PASS=0; FAIL=0
ok()   { echo "  ✓ $1"; PASS=$((PASS+1)); }
bad()  { echo "  ✗ $1"; FAIL=$((FAIL+1)); }
check(){ if eval "$2"; then ok "$1"; else bad "$1"; fi; }
wait_for() { for _ in $(seq 1 "${2:-60}"); do eval "$1" && return 0; sleep 1; done; return 1; }
APP_PID=""
cleanup() { [ -n "$APP_PID" ] && kill "$APP_PID" 2>/dev/null; kill $(jobs -p) 2>/dev/null; wait 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
A="$T/app"; B="$T/mate"; mkdir -p "$A" "$B"
code() { "$BIN/idlehands-server" --data "$A/team-data" invite "$1" | sed -n 's/.*: \([A-Z0-9-]*\)$/\1/p' | head -1; }

echo "setup: a team whose server lives inside the app (data in $T)"
"$BIN/idlehands-server" --data "$A/team-data" set-name "E2E squad $PORT" >/dev/null
"$BIN/idlehands-server" --data "$A/team-data" set-admin avinash >/dev/null
C1=$(code avinash); C2=$(code rahul)
# Pair the app's machine once through a temporary server on the same data.
"$BIN/idlehands-server" --data "$A/team-data" serve --listen "127.0.0.1:$PORT" >/dev/null 2>&1 & TMP=$!
wait_for "curl -sf $URL/health >/dev/null" 20
IDLEHANDS_HOME="$A" "$EXE" pair "$URL" "$C1" --name app-mac --level L3 >/dev/null
check "the app binary works as the idlehands CLI (pair)" "[ -f $A/config.json ]"
kill $TMP; wait $TMP 2>/dev/null
python3 - "$A/config.json" <<'PY'
import json,sys; p=sys.argv[1]; c=json.load(open(p))
c["sharing"]["owner_reserve_pct"]=2; c["sharing"]["battery_floor_pct"]=None
json.dump(c,open(p,"w"))
PY
echo "{\"port\": $PORT}" > "$A/host.json"

echo "launch Idlehands.app in the background, as Finder/login would: almost no environment"
# A login shell whose profile adds a tool folder to PATH (like Homebrew or the Android SDK).
mkdir -p "$T/tools"; printf '#!/bin/sh\necho tool-from-login-shell\n' > "$T/tools/ih-marker-tool"; chmod +x "$T/tools/ih-marker-tool"
printf '#!/bin/sh\nexport PATH="%s:/usr/bin:/bin:/usr/sbin:/sbin"\nexport JAVA_TOOL_OPTIONS=-Dfrom.login.shell=1\nshift 3; eval "$1"\n' "$T/tools" > "$T/loginsh"; chmod +x "$T/loginsh"
env -i $GUI_ENV HOME="$HOME" USER="$USER" SHELL="$T/loginsh" PATH=/usr/bin:/bin IDLEHANDS_HOME="$A" "$EXE" --background >"$T/app.out" 2>&1 & APP_PID=$!
check "the app hosts the team server" "wait_for \"curl -sf $URL/health >/dev/null\" 30"
IDLEHANDS_HOME="$B" "$BIN/idlehands" pair "$URL" "$C2" --name mate-mac --level L3 >/dev/null
check "teammate joins the app's team" "[ -f $B/config.json ]"
check "the app's built-in engine lends this machine" "wait_for \"IDLEHANDS_HOME=$B $BIN/idlehands machines | grep -q 'app-mac.*sharing'\" 30"
# Teams are found with the same code the app's Join screen uses (`discover`).
seen() { "$EXE" discover 2>/dev/null | grep -q "$1"; }
# Control: can this network carry our announcements at all? (CI VMs often block multicast.)
CPORT=$((PORT + 7))
"$BIN/idlehands-server" --data "$T/ctl" set-name "Control $PORT" >/dev/null
"$BIN/idlehands-server" --data "$T/ctl" serve --listen "0.0.0.0:$CPORT" --advertise >/dev/null 2>&1 & CTL=$!
if wait_for "seen 'Control $PORT'" 10; then
  MDNS=1
  check "the app's team is found on the network (as the Join screen finds it)" "wait_for \"seen 'E2E squad $PORT'\" 10"
else
  MDNS=0
  echo "  - skipped network discovery checks: this machine's network carries no multicast (a control team was not visible either)"
fi
kill $CTL 2>/dev/null; wait $CTL 2>/dev/null

echo "work sent by the teammate runs inside the app"
OUT=$(IDLEHANDS_HOME="$B" "$BIN/idlehands" run --wait-secs 120 -- 'echo "ran-in-app pid=$$"; exit 3' 2>"$T/run.err"); CODE=$?
check "output comes back from the app's engine" 'grep -q "ran-in-app" <<<"$OUT"'
check "exit code comes back (3)" "[ $CODE -eq 3 ]"
check "job is reported as run on app-mac" "grep -q 'on app-mac' $T/run.err"

OUT=$(IDLEHANDS_HOME="$B" "$BIN/idlehands" run --no-files --wait-secs 120 -- 'ih-marker-tool; echo "jto=$JAVA_TOOL_OPTIONS"' 2>/dev/null)
check "jobs get the login shell's PATH (tools from ~/.zshrc)" 'grep -q tool-from-login-shell <<<"$OUT"'
check "and its other settings (e.g. Java certificate options)" 'grep -q "jto=-Dfrom.login.shell=1" <<<"$OUT"'
check "the app logged that it loaded them" "grep -q 'login shell environment loaded' $A/logs/app.log"

echo "invite links"
if [ "$MAC" = 1 ]; then
  /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP" 2>/dev/null
  open -g "idlehands://join?url=http%3A%2F%2F127.0.0.1%3A9&code=ABCDE-FGHJK" 2>/dev/null
else
  # What the desktop's link handler does: start the app with the link; the running copy receives it.
  env $GUI_ENV IDLEHANDS_HOME="$A" "$EXE" "idlehands://join?url=http%3A%2F%2F127.0.0.1%3A9&code=ABCDE-FGHJK" >/dev/null 2>&1 &
fi
check "a clicked idlehands:// invite link reaches the app" "wait_for \"grep -q 'join link received' $A/logs/app.log\" 15"

echo "single instance and clean shutdown"
env $GUI_ENV IDLEHANDS_HOME="$A" "$EXE" --background >/dev/null 2>&1 & SECOND=$!
sleep 4
check "a second copy of the app exits instead of running twice" "! kill -0 $SECOND 2>/dev/null"
check "the app keeps its log in ~/.idlehands/logs" "[ -s $A/logs/app.log ]"
kill "$APP_PID"
check "quitting (SIGTERM, like logout) hands off and exits" "wait_for '! kill -0 $APP_PID 2>/dev/null' 15"
check "it said so in the log" "grep -q 'handed off; quitting' $A/logs/app.log"
APP_PID=""
check "quitting the app stops its team server" "wait_for '! curl -sf $URL/health >/dev/null' 10"
[ "$MDNS" = 1 ] && check "the team disappears from the network when the app quits" "wait_for \"! seen 'E2E squad $PORT'\" 10"
check "no launch-at-login entry was created by the test" "! grep -rqs \"$T\" ~/Library/LaunchAgents ~/.config/autostart 2>/dev/null"

echo; echo "passed $PASS, failed $FAIL"
[ $FAIL -eq 0 ]

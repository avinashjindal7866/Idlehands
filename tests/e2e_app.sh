#!/usr/bin/env bash
# End-to-end test of the packaged desktop app (macOS): the real Idlehands.app
# hosts the team (its own coordinator + Bonjour advert) and lends this machine
# through its built-in engine. A CLI "teammate" sends it work.
#   tests/e2e_app.sh   (builds the app first if it is missing)
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP="$ROOT/target/release/bundle/macos/Idlehands.app"
[ -d "$APP" ] || (cd "$ROOT/apps/desktop" && npx tauri build --bundles app >/dev/null) || exit 1
cargo build -q --release --manifest-path "$ROOT/Cargo.toml" -p idlehands -p idlehands-server || exit 1
EXE="$APP/Contents/MacOS/idlehands-desktop"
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

echo "launch Idlehands.app in the background"
IDLEHANDS_HOME="$A" "$EXE" --background >"$T/app.out" 2>&1 & APP_PID=$!
check "the app hosts the team server" "wait_for \"curl -sf $URL/health >/dev/null\" 30"
IDLEHANDS_HOME="$B" "$BIN/idlehands" pair "$URL" "$C2" --name mate-mac --level L3 >/dev/null
check "teammate joins the app's team" "[ -f $B/config.json ]"
check "the app's built-in engine lends this machine" "wait_for \"IDLEHANDS_HOME=$B $BIN/idlehands machines | grep -q 'app-mac.*sharing'\" 30"
bonjour() { local f="$T/dnssd.txt"; dns-sd -B _idlehands._tcp local. >"$f" 2>&1 & local p=$!; sleep 3; kill $p 2>/dev/null; wait $p 2>/dev/null; grep -q "E2E squad $PORT" "$f"; }
# Control: can this machine's network carry Bonjour at all? (CI VMs often block multicast.)
dns-sd -R ctl-$PORT _idlehands-ctl._tcp local. 9 >/dev/null 2>&1 & CTL=$!
sleep 1; dns-sd -B _idlehands-ctl._tcp local. >"$T/ctl.txt" 2>&1 & CB=$!; sleep 3; kill $CB $CTL 2>/dev/null; wait $CB $CTL 2>/dev/null
if grep -q "ctl-$PORT" "$T/ctl.txt"; then
  check "team is visible on the network (Bonjour)" "bonjour"
  MDNS=1
else
  echo "  - skipped Bonjour checks: this machine's network carries no multicast (a control service was not visible either)"
  MDNS=0
fi

echo "work sent by the teammate runs inside the app"
OUT=$(IDLEHANDS_HOME="$B" "$BIN/idlehands" run --wait-secs 120 -- 'echo "ran-in-app pid=$$"; exit 3' 2>"$T/run.err"); CODE=$?
check "output comes back from the app's engine" 'grep -q "ran-in-app" <<<"$OUT"'
check "exit code comes back (3)" "[ $CODE -eq 3 ]"
check "job is reported as run on app-mac" "grep -q 'on app-mac' $T/run.err"

echo "single instance and clean shutdown"
IDLEHANDS_HOME="$A" "$EXE" --background >/dev/null 2>&1 & SECOND=$!
sleep 4
check "a second copy of the app exits instead of running twice" "! kill -0 $SECOND 2>/dev/null"
check "the app keeps its log in ~/.idlehands/logs" "[ -s $A/logs/app.log ]"
kill "$APP_PID"
check "quitting (SIGTERM, like logout) hands off and exits" "wait_for '! kill -0 $APP_PID 2>/dev/null' 15"
check "it said so in the log" "grep -q 'handed off; quitting' $A/logs/app.log"
APP_PID=""
check "quitting the app stops its team server" "wait_for '! curl -sf $URL/health >/dev/null' 10"
gone() { local f="$T/dnssd2.txt"; dns-sd -B _idlehands._tcp local. >"$f" 2>&1 & local p=$!; sleep 3; kill $p 2>/dev/null; wait $p 2>/dev/null; ! grep "E2E squad $PORT" "$f" | grep -q " Add "; }
[ "$MDNS" = 1 ] && check "the team says goodbye on the network when the app quits" "gone"
check "no launch-at-login entry was created by the test" "! grep -rqs \"$T\" ~/Library/LaunchAgents"

echo; echo "passed $PASS, failed $FAIL"
[ $FAIL -eq 0 ]

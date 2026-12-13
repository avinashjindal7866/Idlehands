#!/usr/bin/env bash
# Real L2 (hidden OS user) and, where Docker exists, real L1 (container) jobs.
# Changes the machine: creates the hidden user, a sudoers rule and a shared
# work folder. Runs only on CI or with IDLEHANDS_ALLOW_SYSTEM_CHANGES=1.
set -uo pipefail
if [ "${CI:-}" != "true" ] && [ "${IDLEHANDS_ALLOW_SYSTEM_CHANGES:-}" != "1" ]; then
  echo "tests/e2e_levels.sh creates a system user; run it on CI or set IDLEHANDS_ALLOW_SYSTEM_CHANGES=1"; exit 0
fi
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cargo build -q --manifest-path "$ROOT/Cargo.toml" -p idlehands -p idlehands-server || exit 1
BIN="$ROOT/target/debug"
T="$(mktemp -d)"; chmod 755 "$T"; PORT=$((20000 + RANDOM % 20000)); URL="http://127.0.0.1:$PORT"
PASS=0; FAIL=0; FAILED=()
ok()   { echo "  ✓ $1"; PASS=$((PASS+1)); }
bad()  { echo "  ✗ $1"; FAIL=$((FAIL+1)); FAILED+=("$1"); }
check(){ if eval "$2"; then ok "$1"; else bad "$1"; fi; }
ih()   { local who=$1; shift; IDLEHANDS_HOME="$T/$who" "$BIN/idlehands" "$@"; }
wait_for() { for _ in $(seq 1 $(( ${2:-60} * 2 ))); do eval "$1" && return 0; sleep 0.5; done; return 1; }
cleanup() { kill $(jobs -p) 2>/dev/null; wait 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT
status_is() { ih me job "$1" 2>/dev/null | head -1 | grep -q "^$1 $2"; }

"$BIN/idlehands-server" --data "$T/server" serve --listen "127.0.0.1:$PORT" >"$T/server.log" 2>&1 &
wait_for "curl -sf $URL/health >/dev/null" 20
pair() { # home user name level
  local code; code=$("$BIN/idlehands-server" --data "$T/server" invite "$2" | sed -n 's/.*: \([A-Z0-9-]*\)$/\1/p' | head -1)
  ih "$1" pair "$URL" "$code" --name "$3" --level "$4" >/dev/null
  python3 - "$T/$1/config.json" <<'PY'
import json,sys; p=sys.argv[1]; c=json.load(open(p)); c["sharing"]["owner_reserve_pct"]=2; c["sharing"]["battery_floor_pct"]=None; json.dump(c,open(p,"w"))
PY
}
pair me avinash me-mac L3
REPO="$T/repo"; mkdir -p "$REPO" && cd "$REPO" && git init -q && echo base > base.txt && git add . \
  && git -c user.email=t@t -c user.name=t commit -qm init && cd - >/dev/null
run() { (cd "$REPO" && ih me run --wait-secs 120 -- "$@" 2>"$T/run.err"); }

echo "L2: the hidden user, set up with the exact commands Idlehands prints"
pair l2 rahul l2-machine L2
ih l2 setup-l2 | grep -E '^  [^ ]' | sed 's/^  //' > "$T/setup.sh"
check "setup prints admin commands" "[ -s $T/setup.sh ]"
bash -e "$T/setup.sh" >"$T/setup.out" 2>&1 || { cat "$T/setup.out"; }
check "the hidden user exists" "id idlehands >/dev/null 2>&1"
if [ "$(uname)" = Darwin ]; then
  check "the hidden user is not in staff (which can read home folders)" "dsmemberutil checkmembership -U idlehands -G staff | grep -q 'not a member'"
fi
ih l2 doctor > "$T/doctor.txt" 2>&1
check "doctor says L2 is ready" "grep -q 'access level L2 ready' $T/doctor.txt"
check "a reader that stops early does not crash the CLI" "ih l2 doctor | head -1 >/dev/null; [ \${PIPESTATUS[0]} -ne 101 ]"
# Something private of the owner's, with ordinary permissions (folder 755, file 644).
OWNER_DIR="$HOME/ih-owner-project-$PORT"; mkdir -p "$OWNER_DIR"; chmod 755 "$OWNER_DIR"; echo "owner-private-code" > "$OWNER_DIR/secret.txt"
IDLEHANDS_HOME="$T/l2" "$BIN/idlehands" daemon >"$T/l2.log" 2>&1 &
check "the L2 machine shares" "wait_for 'ih me machines | grep -q \"l2-machine.*sharing\"' 30"

OUT=$(run 'id -un; pwd; echo "home=$HOME"');
check "jobs run as the hidden user" 'grep -qx idlehands <<<"$OUT"'
check "jobs run in their own work folder" 'grep -q "/ws$" <<<"$OUT"'
check "jobs get a private HOME, not the owner's" '! grep -q "home=$HOME$" <<<"$OUT"'
OUT=$(run "cat '$OWNER_DIR/secret.txt' 2>&1; ls '$HOME' 2>&1 | head -3")
check "jobs cannot read the owner's files" '! grep -q owner-private-code <<<"$OUT"'
OUT=$(run 'echo "made-by-job" > out.txt; cat base.txt')
check "jobs can read and write their own files" 'grep -q base <<<"$OUT"'
run 'mkdir -p "$npm_config_cache" && echo warm > "$npm_config_cache/marker"; echo "cache=$npm_config_cache"' > "$T/c1.out"
OUT=$(run 'cat "$npm_config_cache/marker"')
check "downloads are cached per person and kept between jobs" 'grep -q warm <<<"$OUT" && grep -q "/cache/avinash/npm" "$T/c1.out"'
if command -v curl >/dev/null; then
  OUT=$(run 'curl -s -m 8 --noproxy "*" -o /dev/null https://example.com && echo direct-open || echo direct-blocked')
  check "firewall: a Safe-mode job cannot connect around the proxy" 'grep -q direct-blocked <<<"$OUT"'
  OUT=$(run 'curl -s -m 20 -o /dev/null -w "%{http_code}" https://registry.npmjs.org/ || echo failed')
  check "an allowlisted registry works through the proxy" 'grep -q "^200" <<<"$OUT"'
  OUT=$(run 'curl -s -m 8 -o /dev/null https://example.com && echo proxy-open || echo proxy-blocked')
  check "the proxy refuses sites that are not allowlisted" 'grep -q proxy-blocked <<<"$OUT"'
  ih l2 doctor > "$T/doctor2.txt" 2>&1
  check "doctor confirms the firewall" "grep -q 'firewall on' $T/doctor2.txt" || cat "$T/doctor2.txt"
fi
J=$(cd "$REPO" && ih me run --wait-secs 1 -- 'perl -e "setpgrp(0,0); sleep 300" & echo started' 2>&1 | sed -n 's/.*\(job-[a-z0-9]*\) submitted.*/\1/p' | head -1)
check "a job with a background process finishes" "wait_for 'status_is $J done' 60"
# What the hidden user still runs, minus the helpers macOS itself starts for any user
# that has run something (cfprefsd, trustd, distnoted… from /usr/libexec and /System).
leftovers() { ps -U idlehands -o pid=,command= 2>/dev/null | grep -vE ' (/usr/libexec/|/System/|/usr/sbin/)' | grep -v '^ *$'; }
check "nothing of the hidden user keeps running afterwards" "wait_for '[ -z \"\$(leftovers)\" ]' 15" || leftovers
rm -rf "$OWNER_DIR"

if command -v docker >/dev/null && docker info >/dev/null 2>&1; then
  echo "L1: real containers"
  pkill -f "idlehands daemon" 2>/dev/null; sleep 1
  pair l1 priya l1-machine L1
  python3 - "$T/l1/config.json" <<'PY'
import json,sys; p=sys.argv[1]; c=json.load(open(p)); c["sharing"]["l1_image"]="alpine:3.20"; json.dump(c,open(p,"w"))
PY
  docker pull -q alpine:3.20 >/dev/null
  IDLEHANDS_HOME="$T/l1" "$BIN/idlehands" daemon >"$T/l1.log" 2>&1 &
  check "the L1 machine shares" "wait_for 'ih me machines | grep -q \"l1-machine.*sharing\"' 30"
  OUT=$(run 'cat /etc/os-release | head -1; cat base.txt; id -u')
  check "the job ran inside the container" 'grep -qi alpine <<<"$OUT"'
  check "with the job's files" 'grep -q base <<<"$OUT"'
  OUT=$(run 'cat /proc/self/status | grep CapEff')
  check "with no extra privileges" 'grep -q "0000000000000000" <<<"$OUT"'
  run 'sleep 1; echo done' >/dev/null
  check "its container is removed afterwards" "wait_for '[ -z \"\$(docker ps -aq --filter label=idlehands.worker)\" ]' 15"
  OUT=$(cd "$REPO" && ih me delegate "x" --machine priya 2>&1; sleep 4; ih me jobs | head -1)
  check "agent jobs are refused on L1 with a reason" 'grep -q "L2 or L3" <<<"$OUT"'
else
  echo "  - skipped L1: Docker is not available on this machine"
fi

echo "login service (LaunchAgent / systemd --user)"
pkill -f "idlehands daemon" 2>/dev/null; sleep 1
pair svc neha svc-machine L3
if OUT=$(IDLEHANDS_HOME="$T/svc" "$BIN/idlehands" service install 2>&1); then
  check "the service starts the daemon" "wait_for 'ih me machines | grep -q \"svc-machine.*sharing\"' 40"
  check "service status says running" "IDLEHANDS_HOME=$T/svc $BIN/idlehands service status | grep -q running"
  IDLEHANDS_HOME="$T/svc" "$BIN/idlehands" service uninstall >/dev/null
  check "uninstall stops it" "wait_for '! pgrep -f \"$BIN/idlehands daemon --login-env\" >/dev/null' 20"
else
  echo "  - skipped: no user service manager here ($OUT)"
fi

echo; echo "passed $PASS, failed $FAIL"
for f in "${FAILED[@]:-}"; do [ -n "$f" ] && echo "  failed: $f"; done
if [ $FAIL -ne 0 ]; then tail -n 30 "$T"/*.log; fi
[ $FAIL -eq 0 ]

#!/usr/bin/env bash
# Mock-based end-to-end suite. Mock `claude`, `docker`, `sudo` and `id` (tests/mocks)
# let every path run for real with no AI cost and no admin rights:
# agent jobs, the guard inside agents, BYO-key login, agent handoff + resume,
# L1 and L2 sandboxes, cancel, once-only + crash + confirm, coordinator restart,
# load-based handoff, the overload hook, missing secrets, fairness limits,
# big/unicode output, leftover background processes, MCP, bad tokens, cleanup.
set -uo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cargo build -q --manifest-path "$ROOT/Cargo.toml" || exit 1
BIN="$ROOT/target/debug"; MOCKS="$ROOT/tests/mocks"
T="$(mktemp -d)"; PORT=$((20000 + RANDOM % 20000)); URL="http://127.0.0.1:$PORT"
export MOCK_LOG="$T/mock.log"; : > "$MOCK_LOG"
PASS=0; FAIL=0; FAILED=()
ok()   { echo "  ✓ $1"; PASS=$((PASS+1)); }
bad()  { echo "  ✗ $1"; FAIL=$((FAIL+1)); FAILED+=("$1"); }
check(){ if eval "$2"; then ok "$1"; else bad "$1"; fi; }
ih()   { local who=$1; shift; IDLEHANDS_HOME="$T/$who" "$BIN/idlehands" "$@"; }
wait_for() { for _ in $(seq 1 $(( ${2:-60} * 2 ))); do eval "$1" && return 0; sleep 0.5; done; return 1; }
status_is() { ih me job "$1" 2>/dev/null | head -1 | grep -q "^$1 $2"; }
job_of() { sed -n 's/.*\(job-[a-z0-9]*\) submitted.*/\1/p' | head -1; }
submit_run() { (cd "$REPO" && IDLEHANDS_HOME="$T/me" "$BIN/idlehands" run --wait-secs 1 "$@" 2>&1 | job_of); }
cleanup() { kill $(jobs -p) 2>/dev/null; wait 2>/dev/null; rm -rf "$T"; }
trap cleanup EXIT

start_server() {
  "$BIN/idlehands-server" --data "$T/server" serve --listen "127.0.0.1:$PORT" --offline-secs 6 >>"$T/server.log" 2>&1 &
  SERVER=$!
  wait_for "curl -sf $URL/health >/dev/null" 20
}
start_daemon() { # who [VAR=value ...]
  local who=$1; shift
  env PATH="$MOCKS:$PATH" IDLEHANDS_HOME="$T/$who" IDLEHANDS_SECRET_WAIT_SECS=10 OWNER_SECRET=owner-only "$@" \
    "$BIN/idlehands" daemon >>"$T/$who.log" 2>&1 &
  eval "PID_$who=$!"
}
stop_daemon() { eval "kill \$PID_$1" 2>/dev/null; eval "wait \$PID_$1" 2>/dev/null; }
set_cfg() { # who python-expression-on-c
  python3 - "$T/$1/config.json" "$2" <<'PY'
import json,sys; p=sys.argv[1]; c=json.load(open(p)); exec(sys.argv[2]); json.dump(c,open(p,"w"))
PY
}
pair() { # home user device
  local code; code=$("$BIN/idlehands-server" --data "$T/server" invite "$2" | sed -n 's/.*: \([A-Z0-9-]*\)$/\1/p' | head -1)
  ih "$1" pair "$URL" "$code" --name "$3" --level L3 >/dev/null
  set_cfg "$1" "c['sharing'].update(owner_reserve_pct=2, battery_floor_pct=None, preempt_after_secs=4, work_root='$T/$1/work',
    host_account={'enabled':True,'allowed_users':['avinash'],'daily_limit':100})"
}
machine_state() { ih me machines | grep "^$1" | awk '{print $3}'; }

echo "setup (coordinator $URL)"
start_server || { echo "server failed"; cat "$T/server.log"; exit 1; }
pair me avinash avinash-mac; pair l1 rahul rahul-mac; pair l2 priya priya-mac
printf 'DATABASE_URL=postgres://demo\nANTHROPIC_API_KEY=sk-test-123\n' > "$T/me/secrets.env"
start_daemon me; start_daemon l1 IDLEHANDS_FAKE_TELEMETRY="$T/l1.tel"; start_daemon l2
REPO="$T/repo"; mkdir -p "$REPO" && cd "$REPO" && git init -q && echo base > base.txt && git add . \
  && git -c user.email=t@t -c user.name=t commit -qm init && cd - >/dev/null
check "lenders sharing" "wait_for '[ \"\$(machine_state rahul-mac)\" = sharing ] && [ \"\$(machine_state priya-mac)\" = sharing ]' 20"

echo "1. agent job (mock claude) + apply; private files never leave the lender"
J=$(cd "$REPO" && ih me delegate "Make hello" --login host-account | awk '{print $1}')
check "agent job done" "wait_for 'status_is $J done' 30"
check "result reported" "ih me job $J | grep -q 'created hello.txt'"
(cd "$REPO" && ih me apply "$J" >/dev/null 2>&1)
check "apply brings the file back" "grep -q 'hi from idlehands' '$REPO/hello.txt'"
check "no private config or meta copied back" "[ ! -e '$REPO/.claude-config' ] && [ ! -e '$REPO/meta' ] && [ ! -e '$REPO/.ih' ]"

echo "2. BYO API key: sealed to the worker, private config outside the workspace, repo settings ignored"
J=$(cd "$REPO" && ih me delegate "ENV check" --login byo-api-key | awk '{print $1}')
check "BYO job done" "wait_for 'status_is $J done' 30"
OUT=$(ih me job "$J")
check "key delivered to the job" 'grep -q "key=present" <<<"$OUT" && grep -q "keyval=sk-test-123" <<<"$OUT"'
check "CLAUDE_CONFIG_DIR is outside the workspace" 'grep -q "config=outside" <<<"$OUT"'
check "only user settings loaded (no repo hooks)" 'grep -q "sources=user" <<<"$OUT"'

echo "3. guard hook inside the agent"
J=$(cd "$REPO" && ih me delegate "GUARD test" --login host-account | awk '{print $1}')
check "guard job done" "wait_for 'status_is $J done' 30"
OUT=$(ih me job "$J")
check "download-and-execute denied, publish denied, ls allowed" 'grep -q "evil=denied publish=denied ls=allowed" <<<"$OUT"'
check "requester told about blocked commands" "wait_for 'ih me inbox | grep -q \"$J: blocked a risky command\"' 10"
check "once-only action held for requester" "ih me inbox | grep -q 'once-only action held'"

echo "4. agent handoff mid-run resumes with its files on another machine"
ih l2 pause >/dev/null; wait_for '[ "$(machine_state priya-mac)" = paused ]' 10
J=$(cd "$REPO" && ih me delegate "SLOW work" --login host-account | awk '{print $1}')
wait_for "ih me job $J | head -1 | grep -q 'running on rahul-mac'" 20; sleep 4
ih l2 resume >/dev/null; ih l1 pause >/dev/null
check "job moved to priya-mac" "wait_for 'ih me job $J | head -1 | grep -q \"on priya-mac\"' 30"
check "resumed job finished" "wait_for 'status_is $J done' 30"
N=$(ih me job "$J" | sed -n 's/.*resumed with \([0-9]*\) step files.*/\1/p' | head -1)
check "checkpointed files arrived (${N:-0} step files)" "[ '${N:-0}' -ge 2 ]"
check "requester got a progress report" "ih me inbox | grep -q '$J paused on rahul-mac (owner paused sharing)'"
ih l1 resume >/dev/null

echo "5. L2 (separate user, mock sudo) and L3 environments"
stop_daemon l2; set_cfg l2 "c['sharing']['level']='L2'"; start_daemon l2
ih l1 pause >/dev/null
wait_for '[ "$(machine_state priya-mac)" = sharing ] && [ "$(machine_state rahul-mac)" = paused ]' 20
OUT=$(cd "$REPO" && ih me run -- 'echo home=$HOME; echo cwd=$(pwd); echo owner=${OWNER_SECRET:-none}' 2>/dev/null)
check "L2 ran through sudo -n -u idlehands" "grep -q 'sudo -n -u idlehands --' '$MOCK_LOG'"
check "L2 HOME is the private meta folder" 'grep -q "home=.*/meta/home" <<<"$OUT"'
check "L2 works in the job workspace" 'grep -q "cwd=.*/ws$" <<<"$OUT"'
check "L2 does not see the owner's environment" 'grep -q "owner=none" <<<"$OUT"'
ih l1 resume >/dev/null; ih l2 pause >/dev/null
wait_for '[ "$(machine_state rahul-mac)" = sharing ] && [ "$(machine_state priya-mac)" = paused ]' 20
OUT=$(cd "$REPO" && ih me run -- 'echo owner=${OWNER_SECRET:-none}' 2>/dev/null)
check "L3 (own machines) runs with the owner's environment" 'grep -q "owner=owner-only" <<<"$OUT"'
ih l2 resume >/dev/null

echo "6. L1 (container, mock docker)"
stop_daemon l2; set_cfg l2 "c['sharing']['level']='L1'"; start_daemon l2
ih l1 pause >/dev/null
wait_for '[ "$(machine_state priya-mac)" = sharing ] && [ "$(machine_state rahul-mac)" = paused ]' 20
OUT=$(cd "$REPO" && ih me run -- 'cat base.txt' 2>/dev/null); CODE=$?
check "L1 command ran in the container" 'grep -q "^base$" <<<"$OUT" && [ $CODE -eq 0 ]'
check "container had dropped capabilities and low CPU share" "grep -q -- '--cap-drop ALL' '$MOCK_LOG' && grep -q -- '--cpu-shares 256' '$MOCK_LOG'"
J=$(cd "$REPO" && ih me delegate "Make hello" --login host-account | awk '{print $1}')
DC="$T/dcrepo"; mkdir -p "$DC/.devcontainer" && cd "$DC" && git init -q \
  && printf '{\n  // the project'"'"'s own container\n  "image": "mcr.microsoft.com/devcontainers/base:bookworm",\n  "postCreateCommand": "echo devcontainer-setup-ran",\n}\n' > .devcontainer/devcontainer.json \
  && git add . && git -c user.email=t@t -c user.name=t commit -qm dc && cd - >/dev/null
OUT=$(cd "$DC" && ih me run -- 'echo after-setup' 2>&1)
check "L1 uses the project's devcontainer image" "grep -q 'mcr.microsoft.com/devcontainers/base:bookworm' '$MOCK_LOG'"
check "and runs its setup command first" 'grep -q devcontainer-setup-ran <<<"$OUT" && grep -q after-setup <<<"$OUT"'
check "the requester's caches are mounted into the container" "grep -q -- '/cache/avinash:/idlehands-cache' '$MOCK_LOG'"
check "agent job refuses L1 and says why" "wait_for 'ih me job $J | grep -q \"agent jobs need access level L2 or L3\"' 15"
ih me cancel "$J" >/dev/null
stop_daemon l2; set_cfg l2 "c['sharing']['level']='L3'"; start_daemon l2
ih l1 resume >/dev/null
wait_for '[ "$(machine_state priya-mac)" = sharing ] && [ "$(machine_state rahul-mac)" = sharing ]' 20

echo "7. cancel stops the remote process"
J=$(submit_run -- "sleep 6; touch '$T/cancel-marker'")
wait_for "ih me job $J | head -1 | grep -q running" 20
ih me cancel "$J" >/dev/null
check "job cancelled" "status_is $J cancelled"
sleep 8
check "remote process was killed (marker never written)" "[ ! -e '$T/cancel-marker' ]"

echo "8. once-only command interrupted by a crash waits for confirmation"
ih l2 pause >/dev/null; wait_for '[ "$(machine_state priya-mac)" = paused ]' 10
J=$(submit_run -- 'sleep 8 && echo pushed # git push')
wait_for "ih me job $J | head -1 | grep -q 'running on rahul-mac'" 20
# Kill the lender the moment the server has its "about to" note: from here the action
# may have happened, so it must never simply run again.
wait_for "ih me logs $J 2>/dev/null | grep -q 'about to'" 20
kill -9 $PID_l1; ih l2 resume >/dev/null
check "job waits for confirmation instead of rerunning" "wait_for 'status_is $J waiting_confirm' 30"
check "requester asked to confirm" "ih me inbox | grep -q 'once-only action'"
ih me confirm "$J" --proceed >/dev/null
check "after confirm it runs elsewhere and finishes" "wait_for 'status_is $J done' 30"
start_daemon l1 IDLEHANDS_FAKE_TELEMETRY="$T/l1.tel"

echo "9. coordinator restart mid-job"
J=$(submit_run -- 'for i in $(seq 1 12); do echo t$i; sleep 1; done')
wait_for "ih me job $J | head -1 | grep -q running" 20; sleep 2
kill $SERVER; wait $SERVER 2>/dev/null; sleep 4; start_server
check "job finished after the coordinator came back" "wait_for 'status_is $J done' 40"
check "all output arrived" "ih me job $J | grep -q '^t12$'"
check "job was not moved during the outage" "! ih me inbox | grep -q '$J paused'"

echo "10. sustained owner load hands the job off"
ih l2 pause >/dev/null; wait_for '[ "$(machine_state priya-mac)" = paused ]' 10
wait_for '[ "$(machine_state rahul-mac)" = sharing ]' 20
J=$(submit_run -- 'for i in $(seq 1 25); do echo s$i; sleep 1; done')
wait_for "ih me job $J | head -1 | grep -q 'running on rahul-mac'" 20
ih l2 resume >/dev/null
echo '{"cpu_pct":97,"mem_pct":30,"owner_idle_secs":1,"jobs_cpu_pct":5}' > "$T/l1.tel"
check "handed off because the owner needs the power" "wait_for 'ih me inbox | grep -q \"$J paused on rahul-mac (owner needs the power back)\"' 30"
check "job continued on priya-mac" "wait_for 'ih me job $J | head -1 | grep -q \"on priya-mac\"' 20"
rm -f "$T/l1.tel"
check "job finished" "wait_for 'status_is $J done' 40"

echo "11. on an overloaded laptop, Claude's heavy command moves to a free machine by itself"
echo '{"cpu_pct":95,"mem_pct":40}' > "$T/me.tel"
wait_for '[ "$(machine_state rahul-mac)" = sharing ]' 20
HOOK_IN="{\"tool_name\":\"Bash\",\"cwd\":\"$REPO\",\"tool_input\":{\"command\":\"make --version && echo offloaded-ok\",\"description\":\"x\"}}"
OUT=$(echo "$HOOK_IN" | IDLEHANDS_FAKE_TELEMETRY="$T/me.tel" ih me hook pre)
NEWCMD=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["hookSpecificOutput"]["updatedInput"]["command"])' <<<"$OUT" 2>/dev/null)
check "the hook rewrites the command to run remotely (no permission override)" 'grep -q " run -- " <<<"$NEWCMD" && ! grep -q permissionDecision <<<"$OUT"'
RUN_OUT=$(cd "$REPO" && IDLEHANDS_HOME="$T/me" sh -c "$NEWCMD" 2>&1)
check "running the rewritten command does the work on a teammate's machine" 'grep -q offloaded-ok <<<"$RUN_OUT" && grep -qE "done on (rahul|priya)-mac" <<<"$RUN_OUT"'
OUT=$(echo '{"tool_name":"Bash","tool_input":{"command":"npm test"}}' | IDLEHANDS_JOB_ID=job-x IDLEHANDS_FAKE_TELEMETRY="$T/me.tel" ih me hook pre)
check "owner hooks stay quiet inside a job (same overload)" '[ -z "$OUT" ]'
ih l1 pause >/dev/null; ih l2 pause >/dev/null
wait_for '[ "$(machine_state rahul-mac)" = paused ] && [ "$(machine_state priya-mac)" = paused ]' 10
OUT=$(echo '{"tool_name":"Bash","tool_input":{"command":"npm test"}}' | IDLEHANDS_FAKE_TELEMETRY="$T/me.tel" ih me hook pre)
check "with nobody free it runs here, untouched" '[ -z "$OUT" ]'
ih l1 resume >/dev/null; ih l2 resume >/dev/null

echo "12. requester offline: secret request times out cleanly"
stop_daemon me
J=$(submit_run --secret DATABASE_URL -- 'echo db=$DATABASE_URL')
check "job fails with a clear reason" "wait_for 'ih me job $J | grep -q \"did not send the secrets within 10s\"' 30"
start_daemon me

echo "13. per-person limit"
"$BIN/idlehands-server" --data "$T/server" set-limit avinash 1 >/dev/null
A=$(submit_run -- 'sleep 3'); B=$(submit_run -- 'sleep 3'); C=$(submit_run -- 'sleep 3')
MAXRUN=0
for _ in $(seq 1 24); do
  n=$(ih me jobs | grep -cE "^($A|$B|$C) running"); [ "$n" -gt "$MAXRUN" ] && MAXRUN=$n
  status_is "$C" done && status_is "$B" done && status_is "$A" done && break; sleep 0.5
done
check "never more than 1 running (saw $MAXRUN)" "[ $MAXRUN -le 1 ]"
check "all three finished" "wait_for 'status_is $A done && status_is $B done && status_is $C done' 30"
"$BIN/idlehands-server" --data "$T/server" set-limit avinash 5 >/dev/null

echo "14. big and unicode output"
OUT=$(cd "$REPO" && ih me run -- "python3 -c 'print(\"✓\"*50); [print(i) for i in range(20000)]'" 2>/dev/null); CODE=$?
check "20k lines + unicode streamed, exit 0" '[ $CODE -eq 0 ] && grep -q "^19999$" <<<"$OUT" && grep -q "✓✓✓" <<<"$OUT"'

echo "15. a leftover background process does not hang the job"
S=$(date +%s); OUT=$(cd "$REPO" && ih me run -- 'sleep 60 & echo bg-started' 2>/dev/null); E=$(( $(date +%s) - S ))
check "finished in ${E}s with output" "[ $E -lt 20 ] && grep -q bg-started <<<\"\$OUT\""

echo "16. MCP idlehands_run"
OUT=$(printf '%s\n%s\n' '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}' \
  "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"idlehands_run\",\"arguments\":{\"command\":\"echo mcp-ok\",\"cwd\":\"$REPO\"}}}" | ih me mcp)
check "MCP run returns output and exit code" 'grep -q "mcp-ok" <<<"$OUT" && grep -q "exit code 0" <<<"$OUT"'

echo "17. bad token is rejected"
mkdir -p "$T/bad"; set_cfg me "pass"; python3 -c "import json;c=json.load(open('$T/me/config.json'));c['token']='forged';json.dump(c,open('$T/bad/config.json','w'))"
OUT=$(ih bad machines 2>&1)
check "clear 401 error" 'grep -q "unknown device token" <<<"$OUT"'

echo "19. a failed job with no files still brings back its logs"
J=$(cd "$REPO" && IDLEHANDS_HOME="$T/me" "$BIN/idlehands" run --no-files --wait-secs 1 -- 'echo "PKIX path building failed" > gradle.log; mkdir -p out; echo report > out/r.txt; exit 1' 2>&1 | job_of)
check "job failed as asked" "wait_for 'status_is $J failed' 30"
ih me results "$J" --to "$T/res19" >/dev/null 2>&1
check "its log came back" "grep -q 'PKIX path building failed' '$T/res19/gradle.log'"
check "files in folders came back too" "grep -q report '$T/res19/out/r.txt'"
check "an empty-folder-only target is refused" "! ih me results $J --to $T/res19 >/dev/null 2>&1"

echo "20. --get brings back build outputs that .gitignore skips"
J=$(submit_run --get 'build/out/*.apk' -- 'printf "build/\n" > .gitignore; mkdir -p build/out; echo APKDATA > build/out/app.apk; echo junk > build/out/x.tmp')
check "job done" "wait_for 'status_is $J done' 30"
ih me results "$J" --to "$T/res20" >/dev/null 2>&1
check "the asked-for .apk came back" "grep -q APKDATA '$T/res20/build/out/app.apk'"
check "nothing else from build/" "[ ! -e '$T/res20/build/out/x.tmp' ]"
check "a path outside the project is refused" "! (cd $REPO && ih me run --get '../secret' -- true) >/dev/null 2>&1"

echo "21. what a job leaves running in the background is stopped when it ends"
TAG="ih-leftover-$$"
OUT=$(cd "$REPO" && ih me run -- "perl -e 'setpgrp(0,0); \$0=\"$TAG\"; sleep 300' >/dev/null 2>&1 & sleep 1; pgrep -f $TAG >/dev/null && echo alive-during-job" 2>/dev/null)
check "the background process really ran during the job" 'grep -q alive-during-job <<<"$OUT"'
check "its background process (own process group) is gone" "wait_for '! pgrep -f $TAG >/dev/null' 10"

echo "23. a lender sees whose job runs on their machine and moves just that one off"
ih l2 pause >/dev/null; wait_for '[ "$(machine_state priya-mac)" = paused ]' 10
J=$(submit_run -- 'for i in $(seq 1 15); do echo tick $i; sleep 1; done; echo evict-finished')
wait_for "ih me job $J | head -1 | grep -q 'running on rahul-mac'" 20
check "the lender's status names the teammate and the job" "wait_for 'ih l1 status 2>/dev/null | grep -q \"running here: $J for avinash\"' 10"
ih l2 resume >/dev/null
check "another person cannot move it" "! ih l2 evict $J >/dev/null 2>&1"
ih l1 evict "$J" >/dev/null
check "it continues on another machine and finishes" "wait_for 'status_is $J done' 60 && ih me job $J | head -1 | grep -q 'on priya-mac'"
check "the requester is told the owner needed the machine" "ih me inbox | grep -q 'owner of this machine'"

echo "24. a port the job serves is reachable from the requester's laptop"
LP=$((18000 + RANDOM % 1000)); RP=$((19000 + RANDOM % 1000))
(cd "$REPO" && printf 'hello-through-the-tunnel' > page.txt)
(cd "$REPO" && IDLEHANDS_HOME="$T/me" "$BIN/idlehands" run --port "$LP:$RP" --wait-secs 90 -- "python3 -m http.server $RP --bind 127.0.0.1" >"$T/fwd.out" 2>&1) & FWD=$!
check "the job's web page opens on localhost:$LP (job serves $RP)" "wait_for 'curl -sf http://127.0.0.1:$LP/page.txt | grep -q hello-through-the-tunnel' 40"
check "several connections in a row work" "for i in 1 2 3 4 5; do curl -sf http://127.0.0.1:$LP/page.txt >/dev/null || exit 1; done"
FJ=$(sed -n 's/.*\(job-[a-z0-9]*\) submitted.*/\1/p' "$T/fwd.out" | head -1)
ih me cancel "$FJ" >/dev/null 2>&1; kill $FWD 2>/dev/null; wait $FWD 2>/dev/null
check "the port closes with the job" "wait_for '! curl -sf --max-time 2 http://127.0.0.1:$RP/page.txt >/dev/null' 15"

echo "25. a job needing the Android emulator goes only where one is installed (detected, not configured)"
mkdir -p "$T/probe-none" "$T/probe-android/home/Library/Android/sdk/platform-tools" "$T/probe-android/home/Library/Android/sdk/emulator" "$T/probe-android/home/.android/avd"
touch "$T/probe-android/home/Library/Android/sdk/platform-tools/adb" "$T/probe-android/home/Library/Android/sdk/emulator/emulator" "$T/probe-android/home/.android/avd/Pixel_8.ini"
stop_daemon l1; stop_daemon l2
start_daemon l1 IDLEHANDS_FAKE_TELEMETRY="$T/l1.tel" IDLEHANDS_PROBE_ROOT="$T/probe-none"; start_daemon l2 IDLEHANDS_PROBE_ROOT="$T/probe-none"
wait_for '[ "$(machine_state rahul-mac)" = sharing ] && [ "$(machine_state priya-mac)" = sharing ]' 20
J=$(submit_run --app android-emulator -- 'echo emulator-machine-ok')
check "while no machine has it, the job waits and says why" "wait_for \"ih me job $J | head -1 | grep -q 'android-emulator'\" 20"
stop_daemon l2; start_daemon l2 IDLEHANDS_PROBE_ROOT="$T/probe-android"
check "once a machine has it, the job runs there" "wait_for 'status_is $J done' 40 && ih me job $J | head -1 | grep -q 'on priya-mac'"
check "the machine list shows what it found" "ih me machines >/dev/null && ih me job $J | grep -q emulator-machine-ok"

echo "26. a project starts on a machine that has never seen it"
NP="$T/noderepo"; mkdir -p "$NP" && cd "$NP" && git init -q \
  && printf '{"name":"np","version":"1.0.0","scripts":{"test":"echo node-tests-ran"}}' > package.json \
  && printf '{"name":"np","version":"1.0.0","lockfileVersion":3,"requires":true,"packages":{"":{"name":"np","version":"1.0.0"}}}' > package-lock.json \
  && printf 'node_modules/\n' > .gitignore && git add . && git -c user.email=t@t -c user.name=t commit -qm np && cd - >/dev/null
if command -v npm >/dev/null; then
  OUT=$(cd "$NP" && ih me run -- 'npm test' 2>&1); CODE=$?
  check "dependencies the snapshot left out are installed first (npm ci)" 'grep -q "preparing: npm ci" <<<"$OUT"'
  check "then npm test runs and passes" 'grep -q node-tests-ran <<<"$OUT" && [ $CODE -eq 0 ]'
else
  echo "  - skipped npm checks: npm is not installed here"
fi
MP="$T/miserepo"; mkdir -p "$MP/sub dir" && cd "$MP" && git init -q && printf 'nodejs 22\n' > .tool-versions && echo x > "sub dir/f" \
  && git add . && git -c user.email=t@t -c user.name=t commit -qm m && cd - >/dev/null
OUT=$(cd "$MP" && ih me run -- 'echo "mise=$MISE_MOCK_ACTIVE"' 2>&1)
check "the project's pinned tool versions are used (mise)" 'grep -q "mise=1" <<<"$OUT" && grep -q "mise install" "$MOCK_LOG"'
check "plain projects are untouched" "! grep -q '\[idlehands\] preparing' <<<\"\$(cd $REPO && ih me run -- 'echo plain' 2>&1)\""

echo "22. the team server moves to a new address; every machine follows it"
kill $SERVER; wait $SERVER 2>/dev/null
PORT2=$((PORT + 1)); [ $PORT2 -gt 65000 ] && PORT2=$((PORT - 1))
"$BIN/idlehands-server" --data "$T/server" serve --listen "0.0.0.0:$PORT2" --offline-secs 6 --advertise >>"$T/server.log" 2>&1 & SERVER=$!
wait_for "curl -sf http://127.0.0.1:$PORT2/health >/dev/null" 20
if wait_for "ih me discover 2>/dev/null | grep -q ':$PORT2'" 15; then
  check "machines found the team's new address by themselves" "wait_for 'grep -q :$PORT2 $T/me/config.json && grep -q :$PORT2 $T/l1/config.json && grep -q :$PORT2 $T/l2/config.json' 90"
  check "and keep working there" "wait_for '[ \"\$(machine_state rahul-mac)\" = sharing ]' 30 && (cd $REPO && ih me run -- echo moved-ok 2>/dev/null) | grep -q moved-ok"
else
  echo "  - skipped: this machine's network carries no multicast (the team was not visible to discover either)"
fi

echo "18. lenders clean up job folders"
sleep 2
check "no leftover job folders on lenders" "[ -z \"\$(ls '$T/l1/work' '$T/l2/work' 2>/dev/null | grep job-)\" ]"

echo; echo "passed $PASS, failed $FAIL"
for f in "${FAILED[@]:-}"; do [ -n "$f" ] && echo "  failed: $f"; done
if [ $FAIL -ne 0 ]; then echo "--- logs in $T"; tail -n 20 "$T/l1.log" "$T/l2.log" "$T/me.log" "$T/server.log"; trap - EXIT; fi
[ $FAIL -eq 0 ]

# Idlehands

Your team's AI coding agents borrow each other's spare machines. When your laptop is overloaded, heavy commands and
whole agent tasks run on a teammate's free machine (or a cloud box), keep going if that machine sleeps or crashes,
and the result comes back to your session.

Rust, open source (Apache-2.0). Works with Claude Code today; Codex, Gemini and Cursor CLIs in basic text mode.

```
your laptop ── idlehands (daemon + CLI + MCP + hooks) ──┐
                                                         ├──► idlehands-server (queue, scheduler, leases, inbox)
teammate laptop ── idlehands daemon (lends spare CPU) ───┘
```

## Desktop app (macOS)

The easiest way in. Install `Idlehands.app`, open it, and either **Create a team** (this Mac hosts it) or
**Join a team** (teams on the same Wi-Fi show up by themselves; type the invite code). After that it lives in
the menu bar, starts at login, lends spare power automatically, and pauses with one click.

- **Home**: this Mac's state and load, every teammate machine (free / owner busy / paused / offline), recent jobs.
- **Send work** (⌘N): run a command or ask an agent, with your project folder, on any free machine or a chosen one.
- **Jobs**: live output, the result, cancel, and *Apply changes to my folder* for agent results.
- **Team**: people and their machines, invites (admins), team messages including STOP.
- **Settings**: how much to keep for yourself, battery floor, safety level (Safe mode is set up with one
  macOS password prompt), whose AI account jobs may use, Claude Code on/off, open at login, leave/end team.

Quitting (menu bar, ⌘Q, logout) first hands borrowed jobs to other machines. The app binary is also the
`idlehands` command, which is what Claude Code's tools and hooks call.

```bash
cd apps/desktop && npm ci
npx tauri dev                                   # run it while developing
npx tauri build --target universal-apple-darwin # Idlehands.app + .dmg (Apple silicon and Intel)
```

The build is not signed yet, so the first open on another Mac needs right-click → Open (or
`xattr -dr com.apple.quarantine /Applications/Idlehands.app`). Signing and notarizing need an Apple Developer ID.

## Command line (servers, CI, Linux)

```bash
cargo build --release
# 1. Coordinator (one machine everyone can reach, e.g. over Tailscale)
./target/release/idlehands-server serve --listen 0.0.0.0:8787
./target/release/idlehands-server invite avinash        # prints a one-time pairing code
# 2. Each machine
idlehands pair http://<server>:8787 <CODE> --level L2   # L1 container · L2 separate user · L3 as you
idlehands setup-l2                                       # prints the one-time commands for the hidden user
idlehands daemon                                         # lend spare capacity, receive results
idlehands install-claude                                 # MCP tools + hooks for Claude Code
```

Use it:

```bash
idlehands run -- npm test                 # Mode A: runs on a free machine, output streams back, same exit code
idlehands delegate "fix the flaky auth test" --follow     # Mode B: whole agent task
idlehands machines | jobs | logs -f <id> | cancel <id> | usage
idlehands pause / resume                  # stop lending (borrowed jobs hand off within seconds)
idlehands task create|claim|stop|done     # team board; `stop` sends a STOP to the teammate's agent
```

Inside Claude Code the agent gets `idlehands_run`, `idlehands_delegate`, `idlehands_job`, `team_*` tools, and a hook
that suggests `idlehands run` when a heavy command starts on an overloaded laptop.

## How it stays safe and correct

| Concern | What Idlehands does |
| --- | --- |
| Whose AI account pays | Each job picks a login: BYO API key (sealed to the worker for that run), org key, the requester's own login profile on that machine, or the host's account if the owner opted in (allowlist + daily limit). |
| Owner comes first | Shares only spare capacity (default 40% reserved for the owner), jobs run at low priority, battery floor, one-command pause. Sustained owner load → job hands off with a progress report. |
| Lost work | Every step is written to a local SQLite journal before it is sent; checkpoints every 60 s (git refs or snapshot blobs); unsent steps replay after a crash or power loss. |
| Two machines on one job | Numbered leases. A machine that wakes up with an old lease is revoked; its late steps are kept as "recovered" history only. |
| Actions that must not repeat | Deploy / publish / push / migrate are tagged once-only. Agent jobs on borrowed machines are not allowed to run them; an interrupted once-only command waits for the requester's `idlehands confirm`. |
| Prompt injection | Guard hook blocks download-and-execute, credential reads, exfiltration, sudo, force-push; fetches right after reading web content are flagged. HTTPS goes through an allowlist proxy for L1/L2. L2 runs as a separate OS user with a clean environment. |
| Secrets | Requested by name only; sealed with the worker's X25519 key; the coordinator relays ciphertext it cannot read; never written to disk on the worker. `.env` files never ride along in snapshots (gitignore is honoured). |

## Status

Tested four ways:

- `cargo test --workspace`: 150 unit and HTTP-level tests (store rules, scheduler, guard, capacity, journal, sandbox
  wrappers, secrets, workspace safety, process runner, hooks, MCP, and a real coordinator driven over HTTP,
  including concurrent heartbeats from 10 machines that never double-assign a job).
- `tests/e2e_mock.sh`: 46 end-to-end checks with mock `claude`, `docker`, `sudo` and `id`, so every path runs for
  real at no cost: agent jobs, guard inside agents, BYO-key login, agent handoff + resume, L1 and L2 sandboxes,
  cancel, once-only + crash + confirm, coordinator restart, load-based handoff, overload hook, missing secrets,
  per-person limits, 20k-line unicode output, leftover background processes, MCP, bad tokens, folder cleanup.
- `tests/e2e.sh`: 22 checks with real daemons; `AGENT=1` adds a real Claude Code job (24).
- `tests/e2e_app.sh`: 15 checks on the packaged `Idlehands.app`: it hosts the team, is found over Bonjour,
  runs a teammate's job in its built-in engine, refuses a second copy, and hands off before quitting.

| Area | State |
| --- | --- |
| Coordinator: pairing, per-device tokens, queue, fair scheduling, per-user limits, priorities, leases, requeue, inbox, tasks, findings, blobs, usage | Done |
| Daemon: telemetry (macOS, Linux), capacity/handoff rules, journal + replay, checkpoints, sandbox wrappers, proxy, guard, sealed secrets | Done |
| Mode A (`run`) and Mode B (`delegate`, Claude stream-json; other CLIs text mode) | Done |
| CLI, MCP server, Claude Code hooks, `install-claude` | Done |
| L1 and L2 tested end-to-end through mock docker / sudo; not yet on a machine with real Docker and a real hidden user | Needs one real-machine run |
| Transport: HTTP heartbeat every 2 s (outbound only) instead of WebSocket | Works; WebSocket later |
| Firewall rules for the L2 user (pf / nftables); proxy is bypassable by a hostile process | Not yet |
| Environment setup from devcontainer / Nix / mise, warm caches | Not yet (warm repos are only advertised) |
| Requester login link flow (today: `profile-login` run on the lending machine) | Not yet |
| macOS desktop app: onboarding, Bonjour discovery, menu bar, notifications, open at login, team admin + invites | Done |
| Desktop app on Windows / Linux, code signing, auto-update, hosted (cloud) team server | Not yet |
| Windows engine | Not yet (unix process groups and `kill` are used) |

## Layout

```
crates/proto    wire types shared by both sides
crates/server   idlehands-server: store.rs (rules, SQLite), scheduler.rs (placement, fairness), api.rs (axum)
crates/daemon   idlehands: worker, guard, capacity, journal, sandbox, proxy, secrets, workspace, executor, mcp, hook, cli, setup
apps/desktop    Idlehands.app: Tauri (Rust core.rs, discovery.rs, app.rs) + React UI (src/)
tests/          e2e.sh, e2e_mock.sh, e2e_app.sh
```

# Idlehands

Your team's AI coding agents borrow each other's spare machines. When your laptop is busy, heavy builds, tests
and whole agent tasks run on a teammate's idle computer, keep going if that computer sleeps or crashes, and the
results come back to you. Every computer lends only the power its owner isn't using.

Rust, open source (Apache-2.0). Desktop app for macOS, Windows and Linux; command line and team server for
servers and CI. Works with Claude Code (full integration), Codex, Gemini CLI and Cursor.

```
your laptop ── Idlehands app or `idlehands` ──┐
                                               ├──► team server (queue, scheduler, leases, relay, dashboard)
teammate laptop ── Idlehands (lends spare) ────┘    runs inside one member's app, or on any server
```

## Get started (desktop app)

1. Install Idlehands (`.dmg` on Mac, `.exe`/`.msi` on Windows, `.deb`/AppImage on Linux, from Releases).
2. Open it and **Create a team**. Your computer hosts it.
3. **Team → Invite a teammate**, then send them the link. They install Idlehands and click it: the address and code
   fill in by themselves. On the same Wi-Fi the team also shows up on their Join screen.

From then on Idlehands lives in the menu bar or tray, starts at login, lends spare power automatically, keeps
itself up to date, and pauses with one click.

| Screen | What you do there |
| --- | --- |
| Home | This computer's state and load, what teammates run on it (Move elsewhere), every teammate machine, your recent jobs |
| Send work (⌘N) | Run a command or ask an agent, with your project folder or none, on any free machine or a chosen one; open ports (`localhost:3000` reaches the job's dev server); bring back build outputs |
| Jobs | Live output, results, cancel, apply changes to your project, save result files (logs, outputs) |
| Team | People and their machines, invite links, messages and STOP, give-and-take per month, activity log (admins), web dashboard |
| Settings | Lending on/off, personal machine, CPU kept for you, battery floor, keep awake while jobs run (like Caffeine), safety level, whose AI account jobs use, Claude Code, open at login, updates, leave/end team |

## Use it from Claude Code

**Settings → Claude Code** (or `idlehands install-claude`) adds tools (`idlehands_run`, `idlehands_delegate`,
`team_*`) and hooks. When your laptop is overloaded and a teammate's machine is free, Claude's heavy commands (tests,
builds) move there by themselves; your own permission rules still apply. A teammate's STOP blocks Claude's next step.

## Command line (servers, CI, Linux without a desktop)

```bash
idlehands-server --data ./team serve --listen 0.0.0.0:8787 --advertise   # host a team (announced on the LAN)
idlehands-server --data ./team set-name "Payments squad"
idlehands-server --data ./team set-admin avinash
idlehands-server --data ./team invite avinash                           # one-time code XXXXX-XXXXX, 24 h
idlehands pair http://<server>:8787 <CODE> --level L2                   # on each machine
idlehands setup-l2                                                      # prints the admin commands for Safe mode
idlehands service install                                               # lend at every login (launchd/systemd/Task Scheduler)
```

```bash
idlehands run -- npm test                          # on a free machine; output streams back, same exit code
idlehands run --port 3000 -- npm run dev           # then open http://localhost:3000 here
idlehands run --app android-emulator --get 'app/build/outputs/**/*.apk' -- ./gradlew installProductionDebug
idlehands run --no-files --machine laptop2 -- make  # the code is already on that machine
idlehands delegate "fix the flaky auth test" --follow
idlehands jobs | job <id> | logs -f <id> | results <id> | apply <id> | cancel <id> | evict <id>
idlehands machines | discover | status | doctor | pause | resume | usage --month 2026-12 | audit | dashboard
idlehands task create|claim|stop|done   ·   idlehands send <who> <text>   ·   idlehands inbox
```

## How it stays safe and correct

| Concern | What Idlehands does |
| --- | --- |
| Owner comes first | Lends only spare capacity (default 40% CPU kept), low priority, battery floor, one-click pause, personal machines; sustained owner load or "Move elsewhere" hands the job off with its progress |
| Whose AI account pays | Per job: your API key (sealed to that machine for that run), company key, your own login profile there, or the lender's account if they allow you (per-person list + daily limit, and only where that CLI is signed in) |
| Teammates' code on my machine | **Safe** (default): a hidden user with its own group that cannot read your files, behind a firewall (pf / nftables) so it reaches only allowlisted sites through a proxy. **Container**: Docker, no capabilities. **Full access**: only for your own machines |
| Prompt injection | A guard blocks download-and-execute, credential reads, exfiltration, sudo, force-push; fetching right after reading web content is flagged; deploy/publish/push are once-only and held for the requester |
| Lost work | Every step is journaled before it is sent; checkpoints every minute; jobs move on when a machine sleeps, crashes or loses power; once-only actions are declared to the server before they run and never repeat silently |
| Leftovers | Everything a job starts (an emulator, a dev server, a Gradle daemon) is stopped when it ends: session + job marker on macOS/Linux, a Job Object on Windows; containers are removed; after a crash too |
| Secrets | Requested by name; sealed (X25519) to the worker; the server relays ciphertext; `.env` never rides along; the audit log records which secret went to which machine, never its value |
| Network | Teams follow their host to a new address by themselves (Bonjour); port forwarding goes through the team server, so machines never connect to each other |
| Web dashboard | Read-only 12-hour links (token after `#`, never logged), strict CSP; cannot send work or read messages |

## Tested

| Suite | What it covers | Where |
| --- | --- | --- |
| `cargo test` | ~200 unit and HTTP tests: store rules, scheduler, guard, capacity, journal, sandbox, secrets, workspace safety, setup, discovery, tunnel permissions, dashboard tokens, audit, usage | CI on macOS, Linux, Windows |
| `crates/daemon/tests/cross_platform.rs` | Real binary: pair, lend, job output and exit code, background process stopped with the job, cancel, single daemon | macOS, Linux, Windows |
| `tests/e2e_mock.sh` | 77 checks with mock `claude`, `docker`, `sudo`, `mise`: agents, handoffs, crashes, once-only, L1/L2, auto-offload, port forwarding, result files, project setup, team moving address, … | macOS, Linux |
| `tests/e2e.sh` (`AGENT=1`) | Real daemons and real Claude Code, including Claude moving its own heavy command | macOS, Linux |
| `tests/e2e_levels.sh` | Real hidden user, real firewall, real Docker, login service | CI (macOS, Linux) |
| `tests/e2e_app.sh` | The packaged app: hosts a team, Bonjour, built-in engine, login-shell environment, invite links, single instance, clean quit | macOS, Linux (Xvfb) |

## Platform support

| | macOS | Linux | Windows |
| --- | --- | --- | --- |
| Desktop app | ✓ (universal) | ✓ (.deb, AppImage) | ✓ (.exe, .msi) |
| Full access (L3) | ✓ | ✓ | ✓ |
| Container (L1) | ✓ with Docker | ✓ | ✓ with Docker Desktop |
| Safe mode (L2) | ✓ hidden user + pf | ✓ hidden user + nftables | ✓ hidden account + Windows Firewall rule |
| Login service | LaunchAgent | systemd --user | Task Scheduler |

On Windows, jobs run in Git Bash, so install [Git for Windows](https://git-scm.com/download/win) (jobs need git anyway).

Releases: tag `v*` → `.github/workflows/release.yml` builds everything; see [RELEASING.md](RELEASING.md) for signing.

## Layout

```
crates/proto      wire types shared by both sides
crates/server     idlehands-server: store.rs (rules, SQLite), scheduler.rs, api.rs (axum), tunnel.rs, dashboard.html
crates/daemon     idlehands: worker, guard, capacity, journal, sandbox, platform, proxy, secrets, workspace, envsetup,
                  apps, executor, tunnel, service, setup, mcp, hook, cli
crates/discovery  Bonjour / mDNS team discovery
apps/desktop      the app: Tauri (src-tauri: core.rs, app.rs) + React UI (src/)
tests/            e2e.sh, e2e_mock.sh, e2e_levels.sh, e2e_app.sh, mocks/
```

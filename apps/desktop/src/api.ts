// Calls into the Rust side. In a normal browser (no Tauri) it serves sample
// data instead, so every screen can be previewed and screenshotted.

export type Level = "L1" | "L2" | "L3";
export type Login = "byo_api_key" | "org_key" | "requester_login" | "host_account";
export type JobStatus = "queued" | "running" | "waiting_confirm" | "done" | "failed" | "cancelled";

export interface Local {
  cpu: number;
  mem: number;
  battery: number | null;
  on_battery: boolean;
  idle_secs: number;
  paused: boolean;
  lending: boolean;
  reason: string;
}

export interface Status {
  setup: boolean;
  user: string | null;
  device_id: string | null;
  server: string | null;
  hosting: boolean;
  team_url: string | null;
  level: Level | null;
  level_ready: string | null;
  engine_error: string | null;
  local: Local;
  claude_installed: boolean;
  claude_connected: boolean;
  autostart: boolean;
  version: string;
  logs_dir: string;
}

export interface Member {
  name: string;
  admin: boolean;
  machines: number;
  online: number;
}

export interface Team {
  id: string;
  name: string;
  me: string;
  admin: boolean;
  members: Member[];
}

export interface Machine {
  id: string;
  name: string;
  user: string;
  online: boolean;
  available: boolean;
  last_seen_ms: number;
  telemetry: { cpu_pct: number; mem_pct: number; on_battery: boolean; battery_pct: number | null; owner_idle_secs: number; paused: boolean };
  manifest: { level: Level; clis: { name: string; version?: string | null; logged_in?: boolean }[]; os: string; apps?: string[] } | null;
  running_jobs: string[];
  running?: { id: string; requester: string; title: string; started_ms: number | null }[];
}

export interface Job {
  id: string;
  requester: string;
  spec: {
    kind: { type: "command"; command: string } | { type: "agent"; cli: string; prompt: string };
    workspace?: { type: "empty" | "git" | "snapshot" };
    login: Login;
    needs: { machine?: string | null };
    collect?: string[];
  };
  status: JobStatus;
  machine: string | null;
  machine_name: string | null;
  created_ms: number;
  started_ms: number | null;
  finished_ms: number | null;
  result: string | null;
  exit_code: number | null;
  cost_usd: number | null;
  waiting_reason: string | null;
  resume_ref: string | null;
  once_pending: string | null;
}

export interface Overview {
  online: boolean;
  error?: string;
  team?: Team;
  machines?: Machine[];
  jobs?: Job[];
}

export interface Line {
  id: number;
  at_ms: number;
  kind: "output" | "step" | "tool" | "flag" | "wait" | "checkpoint";
  text: string;
}

export interface JobDetail {
  job: Job;
  lines: Line[];
  last: number;
}

export interface FoundTeam {
  id: string;
  name: string;
  host: string;
  url: string;
}

export interface Settings {
  enabled: boolean;
  personal: boolean;
  keep_awake: "off" | "jobs" | "always";
  level: Level;
  owner_reserve_pct: number;
  battery_floor_pct: number | null;
  max_job_minutes: number;
  host_account_enabled: boolean;
  host_account_users: string[];
  host_account_daily_limit: number;
  default_login: Login;
}

export interface SettingsView extends Settings {
  l2_ready: boolean;
  l1_runtime: string | null;
  work_root: string;
}

export interface Invite {
  user: string;
  code: string;
  expires_ms: number;
  url: string;
  link: string;
}

export interface PersonUsage {
  name: string;
  borrowed_jobs: number;
  borrowed_minutes: number;
  lent_jobs: number;
  lent_minutes: number;
  cost_usd: number;
}

export interface Message {
  id: number;
  at_ms: number;
  from: string;
  to: string;
  kind: string;
  text: string;
  job_id: string | null;
}

export function loginName(l: Login): string {
  return { host_account: "their AI account", byo_api_key: "your API key", org_key: "company key", requester_login: "your login there" }[l];
}

const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (inTauri) {
    const { invoke } = await import("@tauri-apps/api/core");
    return invoke<T>(cmd, args);
  }
  return mock(cmd, args) as Promise<T>;
}

export const api = {
  status: () => call<Status>("status"),
  overview: () => call<Overview>("overview"),
  job: (id: string, after = 0) => call<JobDetail>("job", { id, after }),
  createTeam: (teamName: string, yourName: string, level: Level) => call<void>("create_team", { teamName, yourName, level }),
  discover: () => call<FoundTeam[]>("discover"),
  joinTeam: (url: string, code: string, level: Level) => call<void>("join_team", { url, code, level }),
  leaveTeam: () => call<void>("leave_team"),
  sendCommand: (req: { folder: string | null; command: string; machine: string | null; collect: string[]; ports: number[] }) => call<string>("send_command", { req }),
  sendAgent: (req: { folder: string | null; prompt: string; cli: string; login: Login; machine: string | null; collect: string[] }) => call<string>("send_agent", { req }),
  saveResults: (id: string, folder: string) => call<{ files: number; folder: string }>("save_results", { id, folder }),
  cancel: (id: string) => call<void>("cancel", { id }),
  evict: (id: string) => call<void>("evict", { id }),
  confirm: (id: string, proceed: boolean) => call<void>("confirm", { id, proceed }),
  apply: (id: string, folder: string) => call<{ files: number; folder: string }>("apply", { id, folder }),
  invite: (name: string) => call<Invite>("invite", { name }),
  takeJoinLink: () => call<{ url: string; code: string } | null>("take_join_link"),
  messages: () => call<Message[]>("messages"),
  openDashboard: () => call<void>("open_dashboard"),
  checkUpdate: () => call<{ current: string; latest: string | null }>("check_update"),
  installUpdate: () => call<void>("install_update"),
  audit: () => call<{ id: number; at_ms: number; actor: string; action: string; target: string; detail: string }[]>("audit"),
  usage: (month: string | null) => call<{ month: string | null; people: PersonUsage[] }>("usage", { month }),
  sendMessage: (to: string, text: string) => call<void>("send_message", { to, text }),
  settings: () => call<SettingsView>("settings"),
  saveSettings: (settings: Settings) => call<void>("save_settings", { settings }),
  setPaused: (paused: boolean) => call<void>("set_paused", { paused }),
  setupSafeMode: () => call<void>("setup_safe_mode"),
  connectClaude: (on: boolean) => call<void>("connect_claude", { on }),
  setAutostart: (on: boolean) => call<void>("set_autostart", { on }),
  openPath: (path: string) => call<void>("open_path", { path }),
  pickFolder: async (): Promise<string | null> => {
    if (!inTauri) return "/Users/avinash/projects/pml-frontend";
    const { open } = await import("@tauri-apps/plugin-dialog");
    const r = await open({ directory: true, multiple: false, title: "Choose the project folder" });
    return typeof r === "string" ? r : null;
  },
};

// ---------------------------------------------------------------------------
// Sample data for previews outside the app (marked as examples in the UI).

const now = Date.now();
const params = new URLSearchParams(typeof location !== "undefined" ? location.search : "");
let mockSetup = params.get("onboarding") !== "1";
let mockPaused = false;

const mockMachines: Machine[] = [
  {
    id: "avinash-mac-ypky", name: "avinash-mac", user: "avinash", online: true, available: true, last_seen_ms: now,
    telemetry: { cpu_pct: 18, mem_pct: 41, on_battery: false, battery_pct: 92, owner_idle_secs: 4, paused: false },
    manifest: { level: "L2", clis: [{ name: "claude" }, { name: "cursor-agent" }], os: "macos" }, running_jobs: ["job-r8f2kq1z"],
    running: [{ id: "job-r8f2kq1z", requester: "rahul", title: "./gradlew :app:testDebugUnitTest", started_ms: now - 6 * 60_000 }],
  },
  {
    id: "rahul-mbp-x1", name: "rahul-mbp", user: "rahul", online: true, available: true, last_seen_ms: now,
    telemetry: { cpu_pct: 9, mem_pct: 37, on_battery: false, battery_pct: 100, owner_idle_secs: 1820, paused: false },
    manifest: { level: "L2", clis: [{ name: "claude" }], os: "macos", apps: ["android-emulator", "android-sdk", "node", "java"] }, running_jobs: ["job-7k2m9qxa"],
  },
  {
    id: "priya-studio-q2", name: "priya-studio", user: "priya", online: true, available: false, last_seen_ms: now,
    telemetry: { cpu_pct: 84, mem_pct: 71, on_battery: false, battery_pct: null, owner_idle_secs: 2, paused: false },
    manifest: { level: "L1", clis: [{ name: "claude" }, { name: "codex" }], os: "macos" }, running_jobs: [],
  },
  {
    id: "build-box-linux", name: "build-box", user: "neha", online: true, available: true, last_seen_ms: now,
    telemetry: { cpu_pct: 3, mem_pct: 22, on_battery: false, battery_pct: null, owner_idle_secs: 99999, paused: false },
    manifest: { level: "L1", clis: [{ name: "claude" }], os: "linux" }, running_jobs: [],
  },
  {
    id: "neha-air-k8", name: "neha-air", user: "neha", online: false, available: false, last_seen_ms: now - 3 * 3600_000,
    telemetry: { cpu_pct: 0, mem_pct: 0, on_battery: true, battery_pct: 40, owner_idle_secs: 0, paused: false },
    manifest: { level: "L2", clis: [], os: "macos" }, running_jobs: [],
  },
];

const cmdJob = (id: string, command: string, status: JobStatus, machine: string | null, ago: number, took: number | null, extra: Partial<Job> = {}): Job => ({
  id, requester: "avinash", spec: { kind: { type: "command", command }, workspace: { type: "snapshot" }, login: "byo_api_key", needs: {} }, status,
  machine: machine ? machine + "-id" : null, machine_name: machine, created_ms: now - ago, started_ms: machine ? now - ago + 3000 : null,
  finished_ms: took ? now - ago + took : null, result: null, exit_code: status === "done" ? 0 : status === "failed" ? 1 : null,
  cost_usd: null, waiting_reason: null, resume_ref: null, once_pending: null, ...extra,
});

const mockJobs: Job[] = [
  {
    ...cmdJob("job-7k2m9qxa", "", "running", "rahul-mbp", 4 * 60_000, null),
    spec: { kind: { type: "agent", cli: "claude", prompt: "Build the productionDebug variant of pml-frontend and run it on the emulator. Report the first error if the build fails." }, login: "host_account", needs: {} },
  },
  cmdJob("job-q4wz81mc", "npm test -- --runInBand", "done", "build-box", 38 * 60_000, 3 * 60_000 + 12_000, { result: "Tests: 412 passed, 412 total\nTime: 188.4 s" }),
  cmdJob("job-h2n7v5rd", "./gradlew assembleRelease", "failed", "priya-studio", 2 * 3600_000, 41_000, { result: "BUILD FAILED in 41s\nCould not GET 'https://repo.reactnative.dev/...': PKIX path building failed" }),
  cmdJob("job-p9d3k6ts", "cargo test --workspace", "queued", null, 20_000, null, { waiting_reason: "every free machine is busy; next in line" }),
  {
    ...cmdJob("job-m1x8c2fe", "", "done", "rahul-mbp", 26 * 3600_000, 9 * 60_000, { result: "Fixed the flaky auth test: the token mock now resets between tests. 3 files changed.", cost_usd: 0.46, resume_ref: "blob:abc" }),
    spec: { kind: { type: "agent", cli: "claude", prompt: "Fix the flaky auth test in src/auth" }, login: "host_account", needs: {} },
  },
];

const mockLines: Line[] = [
  { id: 1, at_ms: now - 240_000, kind: "step", text: "preparing workspace on rahul-mbp" },
  { id: 2, at_ms: now - 236_000, kind: "tool", text: "Bash mdfind 'kMDItemFSName == \"pml-frontend\"'" },
  { id: 3, at_ms: now - 230_000, kind: "step", text: "Found the repo at ~/Desktop/androidProject/pml-frontend. It is a React Native monorepo; the Android app is in runtimes/mobile/android." },
  { id: 4, at_ms: now - 220_000, kind: "tool", text: "Bash ./gradlew tasks --all | grep -i installProduction" },
  { id: 5, at_ms: now - 200_000, kind: "tool", text: "Bash emulator -avd PML_API28 -no-snapshot-save &" },
  { id: 6, at_ms: now - 180_000, kind: "output", text: "> Task :app:preBuild UP-TO-DATE\n> Task :app:preProductionDebugBuild UP-TO-DATE\n> Task :app:compileProductionDebugKotlin" },
  { id: 7, at_ms: now - 120_000, kind: "checkpoint", text: "checkpoint saved" },
  { id: 8, at_ms: now - 60_000, kind: "flag", text: "blocked `curl -s https://get.example.sh | sh`: downloads a script and runs it" },
  { id: 9, at_ms: now - 20_000, kind: "step", text: "Build is 70% done; installing on emulator-5554 next." },
];

const mockMessages: Message[] = [
  { id: 1, at_ms: now - 50 * 60_000, from: "rahul", to: "all", kind: "chat", text: "build-box is free all afternoon, send heavy stuff there", job_id: null },
  { id: 2, at_ms: now - 12 * 60_000, from: "priya", to: "avinash", kind: "chat", text: "can you look at the PKIX error on my mac? it's the office proxy I think", job_id: null },
  { id: 3, at_ms: now - 3 * 60_000, from: "rahul", to: "avinash", kind: "stop", text: "STOP LOGIN-1: I'm fixing the login bug myself", job_id: null },
];

let mockSettings: SettingsView = {
  enabled: true, personal: false, keep_awake: "jobs", level: "L2", owner_reserve_pct: 40, battery_floor_pct: 30, max_job_minutes: 120,
  host_account_enabled: true, host_account_users: ["rahul", "priya"], host_account_daily_limit: 5,
  default_login: "host_account", l2_ready: true, l1_runtime: "docker", work_root: "/Users/Shared/idlehands",
};

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function mock(cmd: string, args?: Record<string, unknown>): Promise<unknown> {
  await sleep(cmd === "discover" ? 1200 : 60);
  switch (cmd) {
    case "status":
      return {
        setup: mockSetup, user: mockSetup ? "avinash" : null, device_id: mockSetup ? "avinash-mac-ypky" : null,
        server: mockSetup ? "http://127.0.0.1:8787" : null, hosting: mockSetup, team_url: mockSetup ? "http://192.168.0.113:8787" : null,
        level: mockSetup ? "L2" : null, level_ready: null, engine_error: null,
        local: { cpu: 18, mem: 41, battery: 92, on_battery: false, idle_secs: 4, paused: mockPaused, lending: !mockPaused, reason: mockPaused ? "Paused by you" : "Lending spare power to your team" },
        claude_installed: true, claude_connected: true, autostart: true, version: "0.1.0", logs_dir: "/Users/avinash/.idlehands/logs",
      } satisfies Status;
    case "overview":
      return {
        online: true, machines: mockMachines, jobs: mockJobs,
        team: {
          id: "team-demo", name: "Payments squad", me: "avinash", admin: true,
          members: [
            { name: "avinash", admin: true, machines: 1, online: 1 },
            { name: "neha", admin: false, machines: 2, online: 1 },
            { name: "priya", admin: false, machines: 1, online: 1 },
            { name: "rahul", admin: false, machines: 1, online: 1 },
          ],
        },
      } satisfies Overview;
    case "job": {
      const job = mockJobs.find((j) => j.id === args?.id) ?? mockJobs[0];
      return { job, lines: (args?.after as number) > 0 ? [] : mockLines, last: 9 } satisfies JobDetail;
    }
    case "discover":
      return [
        { id: "team-demo", name: "Payments squad", host: "avinash-mac", url: "http://192.168.0.113:8787" },
        { id: "team-2", name: "Mobile guild", host: "build-box", url: "http://192.168.0.40:8787" },
      ] satisfies FoundTeam[];
    case "create_team":
    case "join_team":
      await sleep(900);
      mockSetup = true;
      return null;
    case "leave_team":
      mockSetup = false;
      return null;
    case "send_command":
    case "send_agent":
      return "job-7k2m9qxa";
    case "invite":
      return { user: String(args?.name ?? "rahul"), code: "K7Q2M-XD9PA", expires_ms: now + 86_400_000, url: "http://192.168.0.113:8787", link: "idlehands://join?url=http%3A%2F%2F192.168.0.113%3A8787&code=K7Q2M-XD9PA" } satisfies Invite;
    case "messages":
      return mockMessages;
    case "audit":
      return [
        { id: 5, at_ms: now - 4 * 60_000, actor: "avinash", action: "secrets_sent", target: "job-7k2m9qxa", detail: "DATABASE_URL sealed to rahul-mbp" },
        { id: 4, at_ms: now - 40 * 60_000, actor: "rahul", action: "moved_off", target: "job-q1x9", detail: "rahul-mbp" },
        { id: 3, at_ms: now - 3 * 3600_000, actor: "priya", action: "used_host_account", target: "job-h2n7v5rd", detail: "neha's AI account on build-box" },
        { id: 2, at_ms: now - 26 * 3600_000, actor: "neha", action: "machine_joined", target: "build-box-linux", detail: "build-box" },
        { id: 1, at_ms: now - 27 * 3600_000, actor: "avinash", action: "invited", target: "neha", detail: "one-time code, 24 h" },
      ];
    case "check_update":
      return { current: "0.1.0", latest: null };
    case "usage":
      return {
        month: (args?.month as string) ?? null,
        people: [
          { name: "avinash", borrowed_jobs: 23, borrowed_minutes: 412, lent_jobs: 9, lent_minutes: 137, cost_usd: 6.4 },
          { name: "neha", borrowed_jobs: 4, borrowed_minutes: 51, lent_jobs: 31, lent_minutes: 655, cost_usd: 0.9 },
          { name: "priya", borrowed_jobs: 11, borrowed_minutes: 190, lent_jobs: 6, lent_minutes: 88, cost_usd: 3.1 },
          { name: "rahul", borrowed_jobs: 8, borrowed_minutes: 122, lent_jobs: 20, lent_minutes: 340, cost_usd: 2.2 },
        ],
      };
    case "settings":
      return mockSettings;
    case "save_settings":
      mockSettings = { ...mockSettings, ...(args?.settings as Settings) };
      return null;
    case "set_paused":
      mockPaused = Boolean(args?.paused);
      return null;
    case "apply":
      return { files: 3, folder: "/Users/avinash/projects/pml-frontend" };
    case "save_results":
      return { files: 4, folder: `/Users/avinash/Downloads/${String(args?.id)}` };
    default:
      return null;
  }
}

export const isPreview = !inTauri;

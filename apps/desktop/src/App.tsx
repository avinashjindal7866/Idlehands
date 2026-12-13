import { useCallback, useEffect, useState } from "react";
import { api, isPreview, Overview, Status } from "./api";
import { Icon, Logo, ToastHost, useToast } from "./ui";
import Onboarding from "./screens/Onboarding";
import Home from "./screens/Home";
import Jobs from "./screens/Jobs";
import Team from "./screens/Team";
import SettingsScreen from "./screens/Settings";
import NewJob from "./screens/NewJob";

export type Page = "home" | "jobs" | "team" | "settings";

export interface Ctx {
  status: Status;
  ov: Overview;
  refresh: () => void;
  go: (p: Page, jobId?: string) => void;
  newJob: (preset?: { machine?: string; mode?: "command" | "agent" }) => void;
}

function initialPage(): Page {
  const p = new URLSearchParams(location.search).get("page");
  return p === "jobs" || p === "team" || p === "settings" ? p : "home";
}

function Shell({ status, refresh }: { status: Status; refresh: () => void }) {
  const toast = useToast();
  const [page, setPage] = useState<Page>(initialPage);
  const [jobId, setJobId] = useState<string | null>(null);
  const [ov, setOv] = useState<Overview>({ online: true });
  const [composer, setComposer] = useState<null | { machine?: string; mode?: "command" | "agent" }>(
    new URLSearchParams(location.search).get("new") ? { mode: "agent" } : null,
  );

  const loadOv = useCallback(() => {
    api.overview().then(setOv).catch(() => {});
  }, []);
  useEffect(() => {
    loadOv();
    const t = window.setInterval(loadOv, 3000);
    return () => window.clearInterval(t);
  }, [loadOv]);

  useEffect(() => {
    const k = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "n") {
        e.preventDefault();
        setComposer({});
      }
    };
    window.addEventListener("keydown", k);
    return () => window.removeEventListener("keydown", k);
  }, []);

  const go = (p: Page, id?: string) => {
    setPage(p);
    if (id) setJobId(id);
  };
  const ctx: Ctx = { status, ov, refresh: () => { refresh(); loadOv(); }, go, newJob: (preset) => setComposer(preset ?? {}) };
  const l = status.local;
  const running = (ov.jobs ?? []).filter((j) => j.status === "running" || j.status === "queued").length;
  const free = (ov.machines ?? []).filter((m) => m.online && m.available && m.id !== status.device_id).length;
  const lendState = l.paused ? { dot: "", label: "Paused" } : l.lending ? { dot: "ok", label: "Lending" } : { dot: "warn", label: "Not lending" };

  const togglePause = async () => {
    await api.setPaused(!l.paused);
    toast(l.paused ? "Lending resumed" : "Lending paused. Borrowed jobs move to another machine.");
    refresh();
  };

  return (
    <div className="shell">
      <aside className="sidebar drag">
        <div className="team-chip nodrag">
          <span className="team-mark"><Logo size={18} /></span>
          <div className="grow">
            <div className="team-name ellipsis">{ov.team?.name ?? "Your team"}</div>
            <div className="faint" style={{ fontSize: 12 }}>{status.user}{ov.team?.admin ? " · admin" : ""}</div>
          </div>
        </div>
        <nav className="nav nodrag" aria-label="Sections">
          {([
            ["home", "home", "Home", null],
            ["jobs", "jobs", "Jobs", running ? <span className="badge num">{running}</span> : null],
            ["team", "team", "Team", <span className="count">{free ? `${free} free` : ""}</span>],
            ["settings", "settings", "Settings", null],
          ] as const).map(([id, icon, label, extra]) => (
            <button key={id} className={page === id ? "on" : ""} onClick={() => setPage(id)} aria-current={page === id ? "page" : undefined}>
              <Icon name={icon} />
              {label}
              {extra}
            </button>
          ))}
        </nav>
        <div className="this-mac nodrag">
          <div className="state"><span className={`dot ${lendState.dot}`} />This Mac · {lendState.label}</div>
          <small>{l.reason}</small>
          <button className="btn small" onClick={togglePause}>
            <Icon name={l.paused ? "play" : "pause"} size={14} />
            {l.paused ? "Resume lending" : "Pause lending"}
          </button>
        </div>
      </aside>
      <main className="main">
        {page === "home" && <Home ctx={ctx} />}
        {page === "jobs" && <Jobs ctx={ctx} selected={jobId} onSelect={setJobId} />}
        {page === "team" && <Team ctx={ctx} />}
        {page === "settings" && <SettingsScreen ctx={ctx} />}
      </main>
      {composer && (
        <NewJob
          ctx={ctx}
          preset={composer}
          onClose={() => setComposer(null)}
          onSent={(id) => {
            setComposer(null);
            setJobId(id);
            setPage("jobs");
            loadOv();
            toast("Sent. It starts as soon as a machine is free.");
          }}
        />
      )}
    </div>
  );
}

export default function App() {
  const [status, setStatus] = useState<Status | null>(null);
  // Stay in onboarding until its last screen is closed, even once setup is done.
  const [onboarding, setOnboarding] = useState(false);
  useEffect(() => {
    if (status && !status.setup) setOnboarding(true);
  }, [status]);
  const refresh = useCallback(() => {
    api.status().then(setStatus).catch(() => {});
  }, []);
  useEffect(() => {
    refresh();
    const t = window.setInterval(refresh, 2000);
    return () => window.clearInterval(t);
  }, [refresh]);

  return (
    <ToastHost>
      {!status ? (
        <div className="onboard"><div className="spin" /></div>
      ) : status.setup && !onboarding ? (
        <Shell status={status} refresh={refresh} />
      ) : (
        <Onboarding status={status} onDone={() => { refresh(); setOnboarding(false); }} />
      )}
      {isPreview && <div className="preview-note">Preview with example data</div>}
    </ToastHost>
  );
}

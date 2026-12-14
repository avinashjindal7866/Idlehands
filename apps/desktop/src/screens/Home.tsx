import type { Ctx } from "../App";
import type { Job, Machine } from "../api";
import { api } from "../api";
import { ago, Icon, jobTitle, machineState, machineStateInfo, Meter, StatusPill, useToast } from "../ui";
import { useEffect, useState } from "react";

export function JobRow({ j, onClick, on }: { j: Job; onClick: () => void; on?: boolean }) {
  const agent = j.spec.kind.type === "agent";
  const where = j.machine_name ? `on ${j.machine_name}` : j.waiting_reason ? j.waiting_reason : "waiting for a free machine";
  return (
    <button className={`job-row ${on ? "on" : ""}`} onClick={onClick}>
      <span className={`kind-icon ${agent ? "agent" : ""}`}><Icon name={agent ? "spark" : "terminal"} size={13} /></span>
      <div className="grow">
        <div className={`job-title ellipsis ${agent ? "" : "mono"}`}>{jobTitle(j)}</div>
        <div className="job-sub ellipsis">{where} · {ago(j.created_ms)}</div>
      </div>
      <StatusPill s={j.status} />
    </button>
  );
}

function MachineCard({ m, me, onSend }: { m: Machine; me: boolean; onSend: () => void }) {
  const st = machineState(m);
  const info = machineStateInfo[st];
  const t = m.telemetry;
  const clis = m.manifest?.clis.filter((c) => c.logged_in !== false).map((c) => c.name) ?? [];
  const special: Record<string, string> = { "android-emulator": "Android emulator", "ios-simulator": "iOS simulator", xcode: "Xcode", docker: "Docker" };
  const apps = (m.manifest?.apps ?? []).filter((a) => special[a]).map((a) => special[a]);
  return (
    <div className={`card machine ${me ? "me" : ""}`}>
      <div className="machine-head">
        <span className="os"><Icon name={m.manifest?.os === "linux" ? "server" : "laptop"} /></span>
        <div className="grow">
          <h3 className="ellipsis">{m.name}</h3>
          <div className="faint" style={{ fontSize: 12 }}>{me ? "This Mac" : m.user}</div>
        </div>
        <span className={`pill ${info.tone}`}>{info.dot && <span className={`dot ${info.dot}`} />}{info.label}</span>
      </div>
      {st === "offline" ? (
        <div className="faint" style={{ fontSize: 12 }}>Last seen {ago(m.last_seen_ms)}</div>
      ) : (
        <div className="col" style={{ gap: 6 }}>
          <div className="mini"><span>CPU</span><Meter value={t.cpu_pct} /><span className="v">{Math.round(t.cpu_pct)}%</span></div>
          <div className="mini"><span>Memory</span><Meter value={t.mem_pct} /><span className="v">{Math.round(t.mem_pct)}%</span></div>
        </div>
      )}
      <div className="machine-foot">
        {m.manifest && <span className="tag" title="How jobs run there">{m.manifest.level === "L1" ? "Container" : m.manifest.level === "L2" ? "Safe" : "Full access"}</span>}
        {clis.slice(0, 2).map((c) => <span key={c} className="tag">{c}</span>)}
        {apps.slice(0, 2).map((a) => <span key={a} className="tag" title="Detected on this machine">{a}</span>)}
        {m.running_jobs.length > 0 && <span className="tag">{m.running_jobs.length} job{m.running_jobs.length > 1 ? "s" : ""}</span>}
        {!me && st === "sharing" && <button className="btn small" onClick={onSend}>Send here</button>}
      </div>
    </div>
  );
}

export default function Home({ ctx }: { ctx: Ctx }) {
  const { status, ov } = ctx;
  const toast = useToast();
  const l = status.local;
  const [reserve, setReserve] = useState<number | null>(null);
  useEffect(() => {
    api.settings().then((s) => setReserve(s.owner_reserve_pct)).catch(() => {});
  }, []);
  const machines = [...(ov.machines ?? [])].sort((a, b) => Number(b.id === status.device_id) - Number(a.id === status.device_id));
  const others = machines.filter((m) => m.id !== status.device_id);
  const freeCount = others.filter((m) => machineState(m) === "sharing").length;
  const jobs = ov.jobs ?? [];
  const here = machines.find((m) => m.id === status.device_id)?.running ?? [];
  const state = l.paused ? { dot: "", text: "Paused" } : l.lending ? { dot: "ok", text: "Lending spare power" } : { dot: "warn", text: "Not lending right now" };

  return (
    <>
      <div className="topbar drag">
        <h1 className="nodrag">Home</h1>
        <div className="grow" />
        <button className="btn primary nodrag" onClick={() => ctx.newJob()}><Icon name="send" size={14} />Send work</button>
      </div>
      <div className="content">
        {!ov.online && ov.error && (
          <div className="banner bad">
            <Icon name="wifi" />
            <span className="grow">
              Can't reach your team{status.server ? <> at <span className="mono">{status.server.replace(/^https?:\/\//, "")}</span></> : null}.
              {" "}{status.hosting ? "The team server on this Mac isn't answering; restart Idlehands." : "Check the Wi-Fi, or that the computer hosting the team is on."}
              {" "}If this team no longer exists, start over.
            </span>
            <button className="btn small" onClick={async () => {
              try { await api.leaveTeam(); ctx.refresh(); } catch (e) { toast(String(e), true); }
            }}>Start over</button>
          </div>
        )}
        {status.engine_error && <div className="banner bad">{status.engine_error}</div>}
        {status.level_ready && !l.paused && (
          <div className="banner warn">
            <Icon name="shield" />Finish setup to start lending: {status.level_ready.replace(/^.*?: /, "")}
            <button className="btn small" onClick={() => ctx.go("settings")}>Open Settings</button>
          </div>
        )}

        <div className="card hero">
          <div className="hero-left">
            <span className="faint" style={{ fontSize: 12, fontWeight: 600, letterSpacing: "0.04em", textTransform: "uppercase" }}>This Mac</span>
            <div className="hero-state"><span className={`dot ${state.dot}`} /><span className="big">{state.text}</span></div>
            <p className="muted">{l.paused ? "Teammates' jobs won't start here until you resume." : l.lending ? "Teammates' jobs use only the power you're not using. Your apps always come first." : l.reason}</p>
            <div className="row">
              <button className="btn" onClick={async () => { await api.setPaused(!l.paused); ctx.refresh(); toast(l.paused ? "Lending resumed" : "Lending paused"); }}>
                <Icon name={l.paused ? "play" : "pause"} size={14} />{l.paused ? "Resume" : "Pause"}
              </button>
              <span className="faint" style={{ fontSize: 12.5 }}>
                {freeCount > 0 ? `${freeCount} teammate machine${freeCount > 1 ? "s are" : " is"} free for your work` : "No teammate machine is free right now"}
              </span>
            </div>
          </div>
          <div className="hero-right">
            <div className="gauge"><span>CPU</span><Meter value={l.cpu} reserve={reserve ?? undefined} /><span className="v">{Math.round(l.cpu)}%</span></div>
            <div className="gauge"><span>Memory</span><Meter value={l.mem} /><span className="v">{Math.round(l.mem)}%</span></div>
            <div className="gauge">
              <span>Battery</span>
              <Meter value={l.battery ?? 100} tone={l.battery != null && l.battery < 30 ? "warn" : "ok"} />
              <span className="v">{l.battery == null ? "—" : `${Math.round(l.battery)}%`}</span>
            </div>
            {reserve != null && <div className="legend"><span><i />{reserve}% of CPU stays yours</span>{l.on_battery && <span>On battery</span>}</div>}
          </div>
        </div>

        {here.length > 0 && (
          <section className="section">
            <div className="section-head"><h2>On this Mac now</h2><span className="faint">Teammates' work using your spare power</span></div>
            <div className="card jobs-list">
              {here.map((r) => (
                <div key={r.id} className="job-row" style={{ cursor: "default" }}>
                  <span className="kind-icon"><Icon name="hand" size={13} /></span>
                  <div className="grow">
                    <div className="job-title ellipsis">{r.title}</div>
                    <div className="job-sub">{r.requester}{r.started_ms ? ` · started ${ago(r.started_ms)}` : ""}</div>
                  </div>
                  <button className="btn small" onClick={async () => {
                    try { await api.evict(r.id); toast(`Moving ${r.requester}'s job to another machine. They keep its progress.`); } catch (e) { toast(String(e), true); }
                  }}>Move elsewhere</button>
                  <span />
                </div>
              ))}
            </div>
          </section>
        )}

        <section className="section">
          <div className="section-head">
            <h2>Team machines</h2>
            <span className="faint num">{machines.filter((m) => m.online).length} online</span>
            {ov.team?.admin && <button className="link" onClick={() => ctx.go("team")}>Invite a teammate</button>}
          </div>
          {others.length === 0 ? (
            <div className="card empty">
              <Icon name="team" size={22} />
              <div><h3 style={{ color: "var(--fg)" }}>You're the only one here</h3><p>Invite a teammate. Once their computer joins, your heavy work can run there.</p></div>
              {ov.team?.admin && <button className="btn primary" onClick={() => ctx.go("team")}>Invite a teammate</button>}
            </div>
          ) : (
            <div className="machines">
              {machines.map((m) => <MachineCard key={m.id} m={m} me={m.id === status.device_id} onSend={() => ctx.newJob({ machine: m.id })} />)}
            </div>
          )}
        </section>

        <section className="section">
          <div className="section-head">
            <h2>Your recent jobs</h2>
            {jobs.length > 0 && <button className="link" onClick={() => ctx.go("jobs")}>See all</button>}
          </div>
          <div className="card jobs-list">
            {jobs.length === 0 ? (
              <div className="empty">
                <Icon name="send" size={22} />
                <p>Nothing sent yet. Send a build, a test run or a whole task to a free machine.</p>
                <button className="btn primary" onClick={() => ctx.newJob()}>Send work</button>
              </div>
            ) : (
              jobs.slice(0, 5).map((j) => <JobRow key={j.id} j={j} onClick={() => ctx.go("jobs", j.id)} />)
            )}
          </div>
        </section>
      </div>
    </>
  );
}

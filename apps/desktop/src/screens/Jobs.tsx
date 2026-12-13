import { useEffect, useRef, useState } from "react";
import type { Ctx } from "../App";
import { api, Job, JobStatus, Line, loginName } from "../api";
import { clock, copyText, duration, Icon, jobTitle, StatusPill, useToast } from "../ui";
import { JobRow } from "./Home";

type Filter = "all" | "active" | "finished";
const active = (s: JobStatus) => s === "queued" || s === "running" || s === "waiting_confirm";

function Detail({ id, ctx }: { id: string; ctx: Ctx }) {
  const toast = useToast();
  const [job, setJob] = useState<Job | null>(null);
  const [lines, setLines] = useState<Line[]>([]);
  const [busy, setBusy] = useState(false);
  const cursor = useRef(0);
  const logRef = useRef<HTMLDivElement>(null);
  const stick = useRef(true);

  useEffect(() => {
    let alive = true;
    cursor.current = 0;
    setLines([]);
    setJob(null);
    const load = async () => {
      try {
        const d = await api.job(id, cursor.current);
        if (!alive) return;
        setJob(d.job);
        if (d.lines.length) setLines((prev) => [...prev, ...d.lines].slice(-4000));
        cursor.current = d.last;
      } catch {
        /* keep the last view */
      }
    };
    load();
    const t = window.setInterval(() => load(), 1500);
    return () => {
      alive = false;
      window.clearInterval(t);
    };
  }, [id]);

  useEffect(() => {
    const el = logRef.current;
    if (el && stick.current) el.scrollTop = el.scrollHeight;
  }, [lines]);

  if (!job) return <div className="card detail"><div className="empty"><span className="spin" /></div></div>;

  const k = job.spec.kind;
  const agent = k.type === "agent";
  const took = job.started_ms ? (job.finished_ms ?? Date.now()) - job.started_ms : null;
  const hasFiles = !active(job.status) && !!job.resume_ref?.startsWith("blob:");
  const canApply = hasFiles && job.status === "done" && job.spec.workspace?.type === "snapshot";

  const act = async (f: () => Promise<void>) => {
    setBusy(true);
    try { await f(); } catch (e) { toast(String(e), true); } finally { setBusy(false); }
  };

  return (
    <div className="card detail">
      <div className="detail-head">
        <div className="row" style={{ alignItems: "flex-start" }}>
          <span className={`kind-icon ${agent ? "agent" : ""}`} style={{ marginTop: 3 }}><Icon name={agent ? "spark" : "terminal"} size={13} /></span>
          <div className={`detail-title grow selectable ${agent ? "" : "mono"}`} style={agent ? undefined : { fontSize: 14 }}>{agent ? k.prompt : k.command}</div>
          <StatusPill s={job.status} />
        </div>
        <div className="facts">
          <span>Machine <b>{job.machine_name ?? "not started"}</b></span>
          {took != null && <span>Time <b className="num">{duration(took)}</b></span>}
          {agent && <span>Agent <b>{k.cli}</b> · {loginName(job.spec.login)}</span>}
          {job.cost_usd != null && <span>Cost <b className="num">${job.cost_usd.toFixed(2)}</b></span>}
          {job.exit_code != null && <span>Exit code <b className="num">{job.exit_code}</b></span>}
          <span className="faint mono">{job.id}</span>
        </div>
        {job.waiting_reason && job.status === "queued" && <div className="banner info"><span className="spin" />Waiting: {job.waiting_reason}</div>}
        {job.status === "waiting_confirm" && (
          <div className="banner warn">
            The job stopped before a once-only step ({job.once_pending}). Run it again?
            <button className="btn small" disabled={busy} onClick={() => act(async () => { await api.confirm(job.id, true); toast("Continuing"); })}>Continue</button>
          </div>
        )}
        <div className="row">
          {active(job.status) && (
            <button className="btn small danger" disabled={busy} onClick={() => act(async () => { await api.cancel(job.id); toast("Cancelled"); ctx.refresh(); })}>
              <Icon name="stop" size={13} />Cancel
            </button>
          )}
          {canApply && (
            <button className="btn small primary" disabled={busy} onClick={() => act(async () => {
              const folder = await api.pickFolder();
              if (!folder) return;
              const r = await api.apply(job.id, folder);
              toast(`Applied ${r.files} changed file${r.files === 1 ? "" : "s"} to ${r.folder.split("/").pop()}. Review them in git.`);
            })}>
              <Icon name="folder" size={13} />Apply changes to my folder
            </button>
          )}
          {hasFiles && (
            <button className="btn small" disabled={busy} onClick={() => act(async () => {
              const folder = await api.pickFolder();
              if (!folder) return;
              const r = await api.saveResults(job.id, folder);
              toast(`Saved ${r.files} file${r.files === 1 ? "" : "s"} to ${r.folder}`);
              api.openPath(r.folder).catch(() => {});
            })}>
              <Icon name="folder" size={13} />Save result files
            </button>
          )}
          {job.result && (
            <button className="btn small" onClick={async () => toast((await copyText(job.result ?? "")) ? "Result copied" : "Select the text to copy it")}>
              <Icon name="copy" size={13} />Copy result
            </button>
          )}
        </div>
      </div>
      <div
        className="log"
        ref={logRef}
        onScroll={(e) => {
          const el = e.currentTarget;
          stick.current = el.scrollHeight - el.scrollTop - el.clientHeight < 40;
        }}
        aria-label="Job log"
      >
        {lines.length === 0 && <span className="t">{active(job.status) ? "Waiting for the first output…" : "No output."}</span>}
        {lines.map((l) => (
          <div key={l.id} className={`l ${l.kind}`}>
            <span className="t">{clock(l.at_ms)}</span>
            <span>{l.kind === "flag" ? "⛔ " : l.kind === "tool" ? "› " : ""}{l.text}</span>
          </div>
        ))}
      </div>
      {job.result && (
        <div className="result">
          <h3>{job.status === "failed" ? "What went wrong" : "Result"}</h3>
          <pre className="selectable">{job.result}</pre>
        </div>
      )}
    </div>
  );
}

export default function Jobs({ ctx, selected, onSelect }: { ctx: Ctx; selected: string | null; onSelect: (id: string) => void }) {
  const [filter, setFilter] = useState<Filter>("all");
  const jobs = (ctx.ov.jobs ?? []).filter((j) => (filter === "all" ? true : filter === "active" ? active(j.status) : !active(j.status)));
  const current = selected ?? ctx.ov.jobs?.[0]?.id ?? null;

  return (
    <>
      <div className="topbar drag">
        <h1 className="nodrag">Jobs</h1>
        <div className="seg nodrag" role="tablist">
          {(["all", "active", "finished"] as const).map((f) => (
            <button key={f} role="tab" aria-selected={filter === f} className={filter === f ? "on" : ""} onClick={() => setFilter(f)}>
              {f === "all" ? "All" : f === "active" ? "Running" : "Finished"}
            </button>
          ))}
        </div>
        <div className="grow" />
        <button className="btn primary nodrag" onClick={() => ctx.newJob()}><Icon name="send" size={14} />Send work</button>
      </div>
      <div className="content" style={{ overflow: "hidden" }}>
        {(ctx.ov.jobs ?? []).length === 0 ? (
          <div className="card empty" style={{ marginTop: 8 }}>
            <Icon name="jobs" size={22} />
            <p>Jobs you send show up here with live output.</p>
            <button className="btn primary" onClick={() => ctx.newJob()}>Send work</button>
          </div>
        ) : (
          <div className="split">
            <div className="card jobs-list" style={{ alignSelf: "start", maxHeight: "100%" }}>
              {jobs.length === 0 && <div className="empty">Nothing here.</div>}
              {jobs.map((j) => <JobRow key={j.id} j={j} on={j.id === current} onClick={() => onSelect(j.id)} />)}
            </div>
            {current && <Detail key={current} id={current} ctx={ctx} />}
          </div>
        )}
      </div>
    </>
  );
}

export { jobTitle };

import { useEffect, useRef, useState } from "react";
import type { Ctx } from "../App";
import { api, Invite, Message, PersonUsage } from "../api";
import { ago, Avatar, copyText, Icon, Modal, useToast } from "../ui";

function InviteModal({ ctx, onClose }: { ctx: Ctx; onClose: () => void }) {
  const toast = useToast();
  const [name, setName] = useState("");
  const [inv, setInv] = useState<Invite | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const create = async () => {
    setBusy(true);
    setError(null);
    try { setInv(await api.invite(name.trim())); } catch (e) { setError(String(e)); } finally { setBusy(false); }
  };
  const team = ctx.ov.team?.name ?? "your team";

  return (
    <Modal title={inv ? `Invite for ${inv.user}` : "Invite a teammate"} icon="plus" onClose={onClose}
      foot={inv ? <button className="btn primary" onClick={onClose}>Done</button> : (
        <><button className="btn" onClick={onClose}>Cancel</button>
          <button className="btn primary" disabled={busy || !/^[a-zA-Z0-9_ -]{1,40}$/.test(name.trim())} onClick={create}>{busy && <span className="spin" />}Create invite</button></>
      )}>
      {!inv ? (
        <>
          <div className="field">
            <label htmlFor="who">Their name</label>
            <input id="who" className="input" placeholder="rahul" value={name} autoFocus onChange={(e) => setName(e.target.value)} onKeyDown={(e) => e.key === "Enter" && name.trim() && create()} />
            <span className="hint">Use the same name again to add another computer for the same person.</span>
          </div>
          {error && <div className="banner bad">{error}</div>}
        </>
      ) : (
        <>
          <div className="col" style={{ gap: 8 }}>
            <div className="code-box selectable num">{inv.code}</div>
            <div className="row">
              <button className="btn primary grow" onClick={async () => toast((await copyText(`Join ${team} on Idlehands: ${inv.link}\n(or open Idlehands → Join a team, address ${inv.url}, code ${inv.code})`)) ? "Invite copied. Paste it in Slack or email." : "Select the code to copy it")}>
                <Icon name="link" size={14} />Copy invite link
              </button>
              <button className="btn" onClick={async () => toast((await copyText(inv.code)) ? "Code copied" : "Select the code to copy it")}>
                <Icon name="copy" size={14} />Code only
              </button>
            </div>
          </div>
          <ol className="steps">
            <li><span>On their computer, install <b>Idlehands</b>, then click the invite link: the address and code fill in by themselves.</span></li>
            <li><span>Choose <b>Join a team</b>. On the same Wi-Fi, <b>{team}</b> shows up by itself. Elsewhere, they enter <b className="mono selectable">{inv.url}</b>.</span></li>
            <li><span>Type the code. It works once and expires in 24 hours.</span></li>
          </ol>
        </>
      )}
    </Modal>
  );
}

function monthKey(offset: number): string {
  const d = new Date();
  d.setUTCDate(1);
  d.setUTCMonth(d.getUTCMonth() - offset);
  return `${d.getUTCFullYear()}-${String(d.getUTCMonth() + 1).padStart(2, "0")}`;
}

const hours = (m: number) => (m < 60 ? `${Math.round(m)} min` : `${(m / 60).toFixed(1)} h`);

function Usage() {
  const [period, setPeriod] = useState<"this" | "last" | "all">("this");
  const [rows, setRows] = useState<PersonUsage[] | null>(null);
  useEffect(() => {
    setRows(null);
    const month = period === "this" ? monthKey(0) : period === "last" ? monthKey(1) : null;
    api.usage(month).then((u) => setRows(u.people)).catch(() => setRows([]));
  }, [period]);
  const max = Math.max(1, ...(rows ?? []).flatMap((r) => [r.borrowed_minutes, r.lent_minutes]));
  return (
    <section className="section">
      <div className="section-head">
        <h2>Give and take</h2>
        <span className="faint">Time each person borrowed and lent</span>
        <div className="seg" role="tablist" style={{ marginLeft: "auto" }}>
          {(["this", "last", "all"] as const).map((p) => (
            <button key={p} role="tab" aria-selected={period === p} className={period === p ? "on" : ""} onClick={() => setPeriod(p)}>
              {p === "this" ? "This month" : p === "last" ? "Last month" : "All time"}
            </button>
          ))}
        </div>
      </div>
      <div className="card" style={{ overflowX: "auto" }}>
        {!rows ? <div className="empty"><span className="spin" /></div> : rows.length === 0 ? <div className="empty">No jobs yet.</div> : (
          <table className="usage">
            <thead><tr><th>Person</th><th>Borrowed</th><th /><th>Lent</th><th /><th className="r">AI cost</th></tr></thead>
            <tbody>
              {rows.map((r) => (
                <tr key={r.name}>
                  <td><div className="row" style={{ gap: 8 }}><Avatar name={r.name} />{r.name}</div></td>
                  <td className="num">{r.borrowed_jobs} jobs · {hours(r.borrowed_minutes)}</td>
                  <td style={{ width: "18%" }}><div className="meter"><i style={{ width: `${(100 * r.borrowed_minutes) / max}%`, background: "var(--accent)" }} /></div></td>
                  <td className="num">{r.lent_jobs} jobs · {hours(r.lent_minutes)}</td>
                  <td style={{ width: "18%" }}><div className="meter"><i style={{ width: `${(100 * r.lent_minutes) / max}%` }} /></div></td>
                  <td className="num r">${r.cost_usd.toFixed(2)}</td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </section>
  );
}

const actionText: Record<string, string> = {
  machine_joined: "added a computer",
  invited: "invited",
  secrets_sent: "sent secrets for",
  used_host_account: "used a teammate's AI account for",
  moved_off: "moved a job off their machine:",
  cancelled: "cancelled",
  confirmed_once_only: "confirmed a once-only step for",
  declined_once_only: "declined a once-only step for",
  made_admin: "became an admin:",
  removed_admin: "is no longer an admin:",
};

function Activity() {
  const [log, setLog] = useState<Awaited<ReturnType<typeof api.audit>> | null>(null);
  useEffect(() => {
    api.audit().then(setLog).catch(() => setLog([]));
  }, []);
  return (
    <section className="section">
      <div className="section-head"><h2>Activity</h2><span className="faint">Admins only · kept on the team server</span></div>
      <div className="card people">
        {!log ? <div className="empty"><span className="spin" /></div> : log.length === 0 ? <div className="empty">Nothing yet.</div> : log.slice(0, 30).map((e) => (
          <div key={e.id} className="person">
            <Avatar name={e.actor} />
            <div className="grow">
              <div className="ellipsis"><b>{e.actor}</b> {actionText[e.action] ?? e.action} <span className="mono">{e.target}</span></div>
              {e.detail && <div className="faint ellipsis" style={{ fontSize: 12 }}>{e.detail}</div>}
            </div>
            <span className="faint" style={{ fontSize: 12, whiteSpace: "nowrap" }}>{ago(e.at_ms)}</span>
          </div>
        ))}
      </div>
    </section>
  );
}

export default function Team({ ctx }: { ctx: Ctx }) {
  const toast = useToast();
  const [inviting, setInviting] = useState(false);
  const [msgs, setMsgs] = useState<Message[]>([]);
  const [to, setTo] = useState("all");
  const [text, setText] = useState("");
  const listRef = useRef<HTMLDivElement>(null);
  const team = ctx.ov.team;
  const machines = ctx.ov.machines ?? [];

  const load = () => api.messages().then(setMsgs).catch(() => {});
  useEffect(() => {
    load();
    const t = window.setInterval(load, 4000);
    return () => window.clearInterval(t);
  }, []);
  useEffect(() => {
    if (listRef.current) listRef.current.scrollTop = listRef.current.scrollHeight;
  }, [msgs.length]);

  const send = async () => {
    if (!text.trim()) return;
    try { await api.sendMessage(to, text.trim()); setText(""); load(); } catch (e) { toast(String(e), true); }
  };

  return (
    <>
      <div className="topbar drag">
        <h1 className="nodrag">{team?.name ?? "Team"}</h1>
        <div className="grow" />
        <button className="btn nodrag" onClick={() => api.openDashboard().catch((e) => toast(String(e), true))}><Icon name="link" size={14} />Open web dashboard</button>
        {team?.admin && <button className="btn primary nodrag" onClick={() => setInviting(true)}><Icon name="plus" size={14} />Invite a teammate</button>}
      </div>
      <div className="content">
        <div className="row" style={{ alignItems: "flex-start", gap: 16, flexWrap: "wrap" }}>
          <section className="section grow" style={{ minWidth: 300 }}>
            <div className="section-head"><h2>People</h2><span className="faint num">{team?.members.length ?? 0}</span></div>
            <div className="card people">
              {(team?.members ?? []).map((m) => {
                const theirs = machines.filter((x) => x.user === m.name);
                return (
                  <div key={m.name} className="person">
                    <Avatar name={m.name} />
                    <div className="grow">
                      <div className="row" style={{ gap: 8 }}>
                        <h3>{m.name}</h3>
                        {m.name === team?.me && <span className="tag">You</span>}
                        {m.admin && <span className="tag">Admin</span>}
                      </div>
                      <div className="faint ellipsis" style={{ fontSize: 12 }}>
                        {theirs.length ? theirs.map((x) => `${x.name}${x.online ? "" : " (offline)"}`).join(" · ") : "No computer joined yet"}
                      </div>
                    </div>
                    <span className={`dot ${m.online ? "ok" : ""}`} title={m.online ? "Online" : "Offline"} />
                  </div>
                );
              })}
            </div>
            {ctx.status.team_url && (
              <div className="card" style={{ padding: 14, display: "flex", gap: 12, alignItems: "center" }}>
                <Icon name="link" />
                <div className="grow">
                  <div className="row" style={{ gap: 8 }}>
                    <h3>Team address</h3>
                    {ctx.status.hosting && <span className="tag" title="This Mac runs the team server">Hosted on this Mac</span>}
                  </div>
                  <div className="mono selectable faint ellipsis">{ctx.status.team_url}</div>
                </div>
              </div>
            )}
          </section>

          <section className="section grow" style={{ minWidth: 340, flexBasis: 380 }}>
            <div className="section-head"><h2>Messages</h2><span className="faint">Your agents get these too</span></div>
            <div className="card">
              <div className="msgs" ref={listRef}>
                {msgs.length === 0 && <div className="empty">No messages yet.</div>}
                {msgs.map((m) => (
                  <div key={m.id} className={`msg ${m.kind === "stop" ? "stop" : ""}`}>
                    <div className="msg-head">
                      <b>{m.from}</b>
                      <span>{m.to === "all" ? "to everyone" : `to ${m.to}`}</span>
                      {m.kind === "stop" && <span className="pill bad" style={{ height: 18 }}>STOP</span>}
                      <span style={{ marginLeft: "auto" }}>{ago(m.at_ms)}</span>
                    </div>
                    <div className="selectable">{m.text}</div>
                  </div>
                ))}
              </div>
              <div className="composer">
                <select className="select" style={{ width: 130 }} value={to} onChange={(e) => setTo(e.target.value)} aria-label="Send to">
                  <option value="all">Everyone</option>
                  {(team?.members ?? []).filter((m) => m.name !== team?.me).map((m) => <option key={m.name} value={m.name}>{m.name}</option>)}
                </select>
                <input className="input grow" placeholder="Write a message" value={text} onChange={(e) => setText(e.target.value)} onKeyDown={(e) => e.key === "Enter" && send()} />
                <button className="btn primary" disabled={!text.trim()} onClick={send} aria-label="Send message"><Icon name="send" size={14} /></button>
              </div>
            </div>
          </section>
        </div>
        <Usage />
        {team?.admin && <Activity />}
      </div>
      {inviting && <InviteModal ctx={ctx} onClose={() => setInviting(false)} />}
    </>
  );
}

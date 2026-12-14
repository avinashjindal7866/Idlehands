import { useEffect, useState } from "react";
import type { Ctx } from "../App";
import { api, Login, SettingsView } from "../api";
import { Icon, loginLabels, Modal, Switch, useToast } from "../ui";
import LevelPicker from "./Level";

export default function SettingsScreen({ ctx }: { ctx: Ctx }) {
  const toast = useToast();
  const [s, setS] = useState<SettingsView | null>(null);
  const [person, setPerson] = useState("");
  const [leaving, setLeaving] = useState(false);
  const [busy, setBusy] = useState(false);
  const [update, setUpdate] = useState<{ current: string; latest: string | null } | null>(null);
  const st = ctx.status;

  const load = () => api.settings().then(setS).catch((e) => toast(String(e), true));
  useEffect(() => { load(); }, []);

  const save = async (next: SettingsView) => {
    const prev = s;
    setS(next);
    try {
      await api.saveSettings(next);
      ctx.refresh();
    } catch (e) {
      setS(prev);
      toast(String(e), true);
    }
  };

  if (!s) return <div className="content"><div className="empty"><span className="spin" /></div></div>;
  const others = (ctx.ov.team?.members ?? []).map((m) => m.name).filter((n) => n !== ctx.ov.team?.me && !s.host_account_users.includes(n));

  return (
    <>
      <div className="topbar drag"><h1 className="nodrag">Settings</h1></div>
      <div className="content">
        <div className="settings">
          <section className="section">
            <h2>Lending this Mac</h2>
            <div className="card set-card">
              <div className="set-row">
                <div className="grow"><h3>Lend spare power to my team</h3><p>Teammates' jobs run here only with power you're not using. Your apps always come first.</p></div>
                <Switch label="Lend spare power" on={s.enabled} onChange={(v) => save({ ...s, enabled: v })} />
              </div>
              <div className="set-row">
                <div className="grow"><h3>Only my own jobs</h3><p>A personal machine: it runs work you send from your other computers, never teammates' jobs.</p></div>
                <Switch label="Only my own jobs" on={s.personal} onChange={(v) => save({ ...s, personal: v })} />
              </div>
              <div className="set-row">
                <div className="grow">
                  <h3>Keep for myself</h3>
                  <p>If your own work needs more than this for 30 seconds, borrowed jobs move to another machine with their progress.</p>
                  <input type="range" min={10} max={90} step={5} value={s.owner_reserve_pct} aria-label="CPU kept for you"
                    onChange={(e) => setS({ ...s, owner_reserve_pct: Number(e.target.value) })}
                    onMouseUp={() => save(s)} onKeyUp={() => save(s)} />
                </div>
                <b className="num" style={{ width: 48, textAlign: "right", fontSize: 15 }}>{s.owner_reserve_pct}%</b>
              </div>
              <div className="set-row">
                <div className="grow"><h3>Stop on low battery</h3><p>On battery below this level, nothing new starts here.</p></div>
                <select className="select" style={{ width: 120 }} value={s.battery_floor_pct ?? "off"}
                  onChange={(e) => save({ ...s, battery_floor_pct: e.target.value === "off" ? null : Number(e.target.value) })}>
                  <option value="off">Never</option>
                  {[20, 30, 50, 80].map((v) => <option key={v} value={v}>Below {v}%</option>)}
                </select>
              </div>
              <div className="set-row">
                <div className="grow"><h3>Keep this computer awake</h3><p>A sleeping computer stops its jobs; they move to another machine and start over. The screen can still turn off. On a Mac, closing the lid still sleeps unless it's plugged into a display.</p></div>
                <select className="select" style={{ width: 160 }} value={s.keep_awake} aria-label="Keep this computer awake"
                  onChange={(e) => save({ ...s, keep_awake: e.target.value as SettingsView["keep_awake"] })}>
                  <option value="jobs">While jobs run</option>
                  <option value="always">Always</option>
                  <option value="off">Never</option>
                </select>
              </div>
              <div className="set-row">
                <div className="grow"><h3>Longest job</h3><p>A borrowed job is stopped after this.</p></div>
                <select className="select" style={{ width: 120 }} value={s.max_job_minutes} onChange={(e) => save({ ...s, max_job_minutes: Number(e.target.value) })}>
                  {[30, 60, 120, 240, 480].map((v) => <option key={v} value={v}>{v < 60 ? `${v} min` : `${v / 60} hour${v > 60 ? "s" : ""}`}</option>)}
                </select>
              </div>
            </div>
          </section>

          <section className="section">
            <h2>How teammates' jobs run here</h2>
            <div className="card set-card">
              <div style={{ padding: "14px 18px" }}><LevelPicker value={s.level} onChange={(l) => save({ ...s, level: l })} /></div>
              {s.level === "L2" && (
                <div className="set-row">
                  <span className={`dot ${s.l2_ready ? "ok" : "warn"}`} />
                  <div className="grow"><h3>{s.l2_ready ? "Safe mode is ready" : "Safe mode needs a one-time setup"}</h3>
                    <p>{s.l2_ready ? `Jobs run as the hidden user “idlehands” in ${s.work_root}.` : "Creates a hidden user that can't read your files. macOS asks for your password once."}</p></div>
                  {!s.l2_ready && (
                    <button className="btn primary" disabled={busy} onClick={async () => {
                      setBusy(true);
                      try { await api.setupSafeMode(); toast("Safe mode is ready"); load(); ctx.refresh(); } catch (e) { toast(String(e), true); } finally { setBusy(false); }
                    }}>{busy && <span className="spin" />}Set up</button>
                  )}
                </div>
              )}
              {s.level === "L1" && (
                <div className="set-row">
                  <span className={`dot ${s.l1_runtime ? "ok" : "warn"}`} />
                  <div className="grow"><h3>{s.l1_runtime ? `Using ${s.l1_runtime}` : "Docker isn't running"}</h3><p>{s.l1_runtime ? "Command jobs run in containers. Agent jobs need Safe or Full access." : "Install and start Docker Desktop, or pick another level."}</p></div>
                </div>
              )}
            </div>
          </section>

          <section className="section">
            <h2>AI accounts</h2>
            <div className="card set-card">
              <div className="set-row">
                <div className="grow"><h3>Let teammates' agents use my Claude login</h3><p>Only the people you list, and at most a few jobs a day.</p></div>
                <Switch label="Share my AI account" on={s.host_account_enabled}
                  onChange={(v) => (v && s.host_account_users.length === 0 ? toast("Add at least one person first") : save({ ...s, host_account_enabled: v }))} />
              </div>
              <div className="set-row" style={{ alignItems: "flex-start" }}>
                <div className="grow col" style={{ gap: 8 }}>
                  <h3>Who may use it</h3>
                  <div className="chips">
                    {s.host_account_users.length === 0 && <span className="hint">Nobody yet.</span>}
                    {s.host_account_users.map((u) => (
                      <span key={u} className="chip">{u}<button aria-label={`Remove ${u}`} onClick={() => save({ ...s, host_account_users: s.host_account_users.filter((x) => x !== u), host_account_enabled: s.host_account_enabled && s.host_account_users.length > 1 })}>×</button></span>
                    ))}
                  </div>
                  <div className="row">
                    <select className="select" style={{ width: 180 }} value={person} onChange={(e) => setPerson(e.target.value)} aria-label="Add a person">
                      <option value="">Add a teammate…</option>
                      {others.map((n) => <option key={n} value={n}>{n}</option>)}
                    </select>
                    <button className="btn" disabled={!person} onClick={() => { save({ ...s, host_account_users: [...s.host_account_users, person] }); setPerson(""); }}>Add</button>
                  </div>
                </div>
                <div className="col" style={{ gap: 6, width: 120 }}>
                  <span className="label">Jobs a day</span>
                  <select className="select" value={s.host_account_daily_limit} onChange={(e) => save({ ...s, host_account_daily_limit: Number(e.target.value) })}>
                    {[1, 3, 5, 10, 25].map((v) => <option key={v} value={v}>{v}</option>)}
                  </select>
                </div>
              </div>
              <div className="set-row">
                <div className="grow"><h3>My jobs use</h3><p>{loginLabels[s.default_login]?.hint}</p></div>
                <select className="select" style={{ width: 200 }} value={s.default_login} onChange={(e) => save({ ...s, default_login: e.target.value as Login })}>
                  {Object.entries(loginLabels).map(([id, l]) => <option key={id} value={id}>{l.label}</option>)}
                </select>
              </div>
            </div>
          </section>

          <section className="section">
            <h2>App</h2>
            <div className="card set-card">
              <div className="set-row">
                <span className="kind-icon agent"><Icon name="spark" size={13} /></span>
                <div className="grow"><h3>Claude Code</h3>
                  <p>{!st.claude_installed ? "Claude Code isn't installed on this Mac." : st.claude_connected ? "Connected. Claude can send heavy work to free machines and hears STOP from teammates." : "Not connected."}</p></div>
                <Switch label="Connect Claude Code" on={st.claude_connected} disabled={!st.claude_installed} onChange={async (v) => {
                  try { await api.connectClaude(v); ctx.refresh(); toast(v ? "Connected. Restart Claude Code to use it." : "Disconnected"); } catch (e) { toast(String(e), true); }
                }} />
              </div>
              <div className="set-row">
                <div className="grow"><h3>Open at login</h3><p>Keeps lending and your job updates going in the menu bar.</p></div>
                <Switch label="Open at login" on={st.autostart} onChange={async (v) => { try { await api.setAutostart(v); ctx.refresh(); } catch (e) { toast(String(e), true); } }} />
              </div>
              <div className="set-row">
                <div className="grow"><h3>Logs</h3><p>For troubleshooting. Nothing is sent anywhere.</p></div>
                <button className="btn" onClick={() => api.openPath(st.logs_dir).catch((e) => toast(String(e), true))}><Icon name="folder" size={14} />Show logs</button>
              </div>
              <div className="set-row">
                <div className="grow"><h3>{st.hosting ? "End this team" : "Leave this team"}</h3>
                  <p>{st.hosting ? "This Mac runs the team. Ending it disconnects everyone." : "Stops lending and removes this Mac from the team."}</p></div>
                <button className="btn danger" onClick={() => setLeaving(true)}><Icon name="out" size={14} />{st.hosting ? "End team" : "Leave"}</button>
              </div>
            </div>
            <div className="card set-card">
              <div className="set-row">
                <div className="grow"><h3>Updates</h3><p>{update == null ? `Idlehands ${st.version}. New versions install by themselves when no teammate's job is running here.` : update.latest ? `Version ${update.latest} is ready (you have ${update.current}).` : `You have the latest version (${update.current}).`}</p></div>
                {update?.latest ? (
                  <button className="btn primary" disabled={busy} onClick={async () => { setBusy(true); try { await api.installUpdate(); } catch (e) { toast(String(e), true); } finally { setBusy(false); } }}>Install and restart</button>
                ) : (
                  <button className="btn" onClick={async () => { try { setUpdate(await api.checkUpdate()); } catch (e) { toast(String(e), true); } }}>Check for updates</button>
                )}
              </div>
            </div>
            <p className="faint" style={{ fontSize: 12 }}>Idlehands {st.version} · {st.user} on {st.device_id}</p>
          </section>
        </div>
      </div>
      {leaving && (
        <Modal title={st.hosting ? "End the team for everyone?" : "Leave the team?"} onClose={() => setLeaving(false)}
          foot={<><button className="btn" onClick={() => setLeaving(false)}>Cancel</button>
            <button className="btn primary" style={{ background: "var(--bad)", borderColor: "var(--bad)", color: "#fff" }} onClick={async () => {
              try { await api.leaveTeam(); setLeaving(false); ctx.refresh(); } catch (e) { toast(String(e), true); }
            }}>{st.hosting ? "End team" : "Leave"}</button></>}>
          <p className="muted">{st.hosting
            ? "The team server on this Mac stops and its history is deleted. Teammates' computers can't reach it any more; they'll need to join a new team."
            : "Jobs running here move to other machines. You can join again later with a new invite."}</p>
        </Modal>
      )}
    </>
  );
}

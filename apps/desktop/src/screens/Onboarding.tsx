import { useEffect, useState } from "react";
import { api, FoundTeam, Level, Status } from "../api";
import { Icon, Logo, Switch, useToast } from "../ui";
import LevelPicker from "./Level";

type Step = "welcome" | "create" | "join" | "done";

function formatCode(v: string): string {
  const c = v.toUpperCase().replace(/[^A-Z0-9]/g, "").slice(0, 10);
  return c.length > 5 ? `${c.slice(0, 5)}-${c.slice(5)}` : c;
}

export default function Onboarding({ status, onDone }: { status: Status; onDone: () => void }) {
  const toast = useToast();
  const [step, setStep] = useState<Step>("welcome");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [level, setLevel] = useState<Level>("L2");

  // create
  const [teamName, setTeamName] = useState("");
  const [yourName, setYourName] = useState("");
  // join
  const [found, setFound] = useState<FoundTeam[] | null>(null);
  const [picked, setPicked] = useState<FoundTeam | null>(null);
  const [manual, setManual] = useState(false);
  const [address, setAddress] = useState("");
  const [code, setCode] = useState("");
  // done
  const [claude, setClaude] = useState(status.claude_connected);

  const scan = () => {
    setFound(null);
    api.discover().then((t) => {
      setFound(t);
      if (t.length === 1) setPicked(t[0]);
      if (t.length === 0) setManual(true);
    });
  };
  useEffect(() => {
    if (step === "join" && !manual) scan();
  }, [step]);

  // A clicked invite link (idlehands://join?…) fills in the Join screen.
  useEffect(() => {
    if (step === "done") return;
    const t = window.setInterval(async () => {
      const l = await api.takeJoinLink().catch(() => null);
      if (l) {
        setManual(true);
        setAddress(l.url);
        setCode(formatCode(l.code));
        setStep("join");
        toast("Invite link opened: check the details and choose how jobs run here");
      }
    }, 800);
    return () => window.clearInterval(t);
  }, [step]);

  const run = async (f: () => Promise<void>) => {
    setBusy(true);
    setError(null);
    try {
      await f();
      setStep("done");
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  const create = () => run(() => api.createTeam(teamName.trim(), yourName.trim(), level));
  const join = () => run(() => api.joinTeam(manual ? address : picked?.url ?? "", code, level));

  const header = (
    <div className="brand">
      <span className="brand-mark"><Logo size={24} /></span>
      <span className="brand-name">Idlehands</span>
    </div>
  );

  if (step === "welcome")
    return (
      <div className="onboard drag">
        <div className="onboard-card nodrag">
          {header}
          <div className="col" style={{ gap: 8 }}>
            <div className="lead">Your team's spare computers, working for your AI agents.</div>
            <p className="muted" style={{ fontSize: 14.5, maxWidth: 500 }}>
              When your laptop is busy, heavy builds and whole agent tasks run on a teammate's idle machine, and the results come back to you.
              Your computer helps others only with power you're not using.
            </p>
          </div>
          <div className="choices">
            <button className="choice" onClick={() => setStep("create")}>
              <span className="ic"><Icon name="plus" /></span>
              <h3>Create a team</h3>
              <p>Start here if you're the first one. This Mac keeps the team running.</p>
            </button>
            <button className="choice" onClick={() => setStep("join")}>
              <span className="ic"><Icon name="wifi" /></span>
              <h3>Join a team</h3>
              <p>A teammate already has Idlehands and gave you a code.</p>
            </button>
          </div>
        </div>
      </div>
    );

  if (step === "create")
    return (
      <div className="onboard drag">
        <div className="onboard-card nodrag">
          {header}
          <div className="progress" aria-hidden><i className="on" /><i /></div>
          <div className="card">
            <h1>Create your team</h1>
            <div className="field">
              <label htmlFor="team">Team name</label>
              <input id="team" className="input" placeholder="Payments squad" value={teamName} onChange={(e) => setTeamName(e.target.value)} autoFocus />
            </div>
            <div className="field">
              <label htmlFor="you">Your name</label>
              <input id="you" className="input" placeholder="avinash" value={yourName} onChange={(e) => setYourName(e.target.value)} />
              <span className="hint">Teammates see this. Letters, numbers and dashes.</span>
            </div>
            <div className="field">
              <span className="label">How should teammates' jobs run on this Mac?</span>
              <LevelPicker value={level} onChange={setLevel} />
              {level === "L2" && <span className="hint">Safe mode needs a one-time setup with your Mac password. You can do it right after this.</span>}
            </div>
            {error && <div className="banner bad">{error}</div>}
            <div className="row">
              <button className="btn ghost" onClick={() => setStep("welcome")}>Back</button>
              <button className="btn primary big" style={{ marginLeft: "auto" }} disabled={busy || !teamName.trim() || !/^[a-zA-Z0-9_ -]{1,40}$/.test(yourName.trim())} onClick={create}>
                {busy ? <span className="spin" /> : null}Create team
              </button>
            </div>
          </div>
        </div>
      </div>
    );

  if (step === "join")
    return (
      <div className="onboard drag">
        <div className="onboard-card nodrag">
          {header}
          <div className="progress" aria-hidden><i className="on" /><i /></div>
          <div className="card">
            <h1>Join a team</h1>
            {!manual && (
              <div className="field">
                <div className="row">
                  <span className="label grow">Teams on this network</span>
                  {found && <button className="link" onClick={scan}>Search again</button>}
                </div>
                {!found ? (
                  <div className="row muted" style={{ padding: "14px 2px" }}><span className="spin" />Looking for teams on this Wi-Fi…</div>
                ) : (
                  <div className="found">
                    {found.map((t) => (
                      <button key={t.id} className={picked?.id === t.id ? "on" : ""} onClick={() => setPicked(t)}>
                        <span className="team-mark"><Logo size={16} /></span>
                        <div className="grow">
                          <h3>{t.name}</h3>
                          <div className="faint" style={{ fontSize: 12 }}>Hosted on {t.host}</div>
                        </div>
                        {picked?.id === t.id && <Icon name="check" />}
                      </button>
                    ))}
                  </div>
                )}
                <button className="link" style={{ alignSelf: "flex-start" }} onClick={() => setManual(true)}>Team not here? Enter its address</button>
              </div>
            )}
            {manual && (
              <div className="field">
                <label htmlFor="addr">Team address</label>
                <input id="addr" className="input mono" placeholder="192.168.0.113:8787" value={address} onChange={(e) => setAddress(e.target.value)} autoFocus />
                <span className="hint">The person who invited you sees it on their Team page. On different networks, use Tailscale or the address of your company's team server.</span>
                {found && found.length > 0 && <button className="link" style={{ alignSelf: "flex-start" }} onClick={() => setManual(false)}>Pick from this network instead</button>}
              </div>
            )}
            <div className="field">
              <label htmlFor="code">Invite code</label>
              <input id="code" className="input code-input" placeholder="XXXXX-XXXXX" value={code} onChange={(e) => setCode(formatCode(e.target.value))} autoComplete="off" spellCheck={false} />
            </div>
            <div className="field">
              <span className="label">How should teammates' jobs run on this computer?</span>
              <LevelPicker value={level} onChange={setLevel} />
            </div>
            {error && <div className="banner bad">{error}</div>}
            <div className="row">
              <button className="btn ghost" onClick={() => setStep("welcome")}>Back</button>
              <button className="btn primary big" style={{ marginLeft: "auto" }} disabled={busy || code.length !== 11 || (manual ? !address.trim() : !picked)} onClick={join}>
                {busy ? <span className="spin" /> : null}Join team
              </button>
            </div>
          </div>
        </div>
      </div>
    );

  return (
    <div className="onboard drag">
      <div className="onboard-card nodrag">
        {header}
        <div className="progress" aria-hidden><i className="on" /><i className="on" /></div>
        <div className="card">
          <h1>You're in</h1>
          <p className="muted">Idlehands now runs in your menu bar and starts when you log in. Close the window any time; it keeps working.</p>
          <div className="checklist">
            <div className="check"><span className="tick"><Icon name="check" size={14} /></span><div className="grow"><h3>Connected to the team</h3><p className="hint">Your jobs can use teammates' free machines.</p></div></div>
            <div className="check"><span className="tick"><Icon name="check" size={14} /></span><div className="grow"><h3>Starts at login</h3><p className="hint">Change it in Settings.</p></div></div>
            {level === "L2" && (
              <div className="check">
                <span className={`tick ${status.level_ready ? "todo" : ""}`}><Icon name={status.level_ready ? "shield" : "check"} size={14} /></span>
                <div className="grow"><h3>Safe mode</h3><p className="hint">{status.level_ready ? "Creates a hidden user for teammates' jobs. Asks for your Mac password once." : "Ready"}</p></div>
                {status.level_ready && (
                  <button className="btn small" onClick={async () => {
                    try { await api.setupSafeMode(); toast("Safe mode is ready"); } catch (e) { toast(String(e), true); }
                  }}>Set up</button>
                )}
              </div>
            )}
            <div className="check">
              <span className={`tick ${claude ? "" : "todo"}`}><Icon name={claude ? "check" : "spark"} size={14} /></span>
              <div className="grow"><h3>Claude Code</h3><p className="hint">{status.claude_installed ? "Lets Claude send heavy work to free machines and hear STOP from teammates." : "Claude Code isn't installed on this Mac. You can connect it later."}</p></div>
              <Switch label="Connect Claude Code" on={claude} disabled={!status.claude_installed} onChange={async (v) => {
                try { await api.connectClaude(v); setClaude(v); } catch (e) { toast(String(e), true); }
              }} />
            </div>
          </div>
          <button className="btn primary big" onClick={onDone}>Open Idlehands<Icon name="arrow" /></button>
        </div>
      </div>
    </div>
  );
}

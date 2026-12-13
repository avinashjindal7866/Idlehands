import { useState } from "react";
import type { Ctx } from "../App";
import { api, Login } from "../api";
import { Icon, loginLabels, machineState, Modal } from "../ui";

const remember = {
  get: (k: string) => {
    try { return localStorage.getItem(k); } catch { return null; }
  },
  set: (k: string, v: string) => {
    try { localStorage.setItem(k, v); } catch { /* private mode */ }
  },
};

export default function NewJob({ ctx, preset, onClose, onSent }: {
  ctx: Ctx;
  preset: { machine?: string; mode?: "command" | "agent" };
  onClose: () => void;
  onSent: (id: string) => void;
}) {
  const [mode, setMode] = useState<"command" | "agent">(preset.mode ?? (remember.get("ih.mode") as "command" | "agent") ?? "command");
  const [folder, setFolder] = useState<string | null>(remember.get("ih.folder"));
  const [sendFiles, setSendFiles] = useState(remember.get("ih.sendFiles") !== "0");
  const [command, setCommand] = useState("");
  const [prompt, setPrompt] = useState("");
  const [cli, setCli] = useState(remember.get("ih.cli") ?? "claude");
  const [login, setLogin] = useState<Login>((remember.get("ih.login") as Login) ?? "host_account");
  const [machine, setMachine] = useState(preset.machine ?? "");
  const [collect, setCollect] = useState("");
  const [ports, setPorts] = useState("");
  const portList = ports.split(/[\s,]+/).filter(Boolean).map(Number);
  const portsOk = portList.every((p) => Number.isInteger(p) && p > 0 && p < 65536);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const machines = (ctx.ov.machines ?? []).filter((m) => m.id !== ctx.status.device_id && m.online);
  const text = mode === "command" ? command : prompt;
  const useFolder = sendFiles && !!folder;

  const send = async () => {
    setBusy(true);
    setError(null);
    try {
      const f = useFolder ? folder : null;
      const get = collect.split(/[\n,]/).map((x) => x.trim()).filter(Boolean);
      const id = mode === "command"
        ? await api.sendCommand({ folder: f, command: command.trim(), machine: machine || null, collect: get, ports: portList })
        : await api.sendAgent({ folder: f, prompt: prompt.trim(), cli, login, machine: machine || null, collect: get });
      remember.set("ih.mode", mode);
      remember.set("ih.cli", cli);
      remember.set("ih.login", login);
      remember.set("ih.sendFiles", sendFiles ? "1" : "0");
      if (folder) remember.set("ih.folder", folder);
      onSent(id);
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(false);
    }
  };

  return (
    <Modal
      title="Send work to a free machine"
      icon="send"
      onClose={onClose}
      foot={
        <>
          <span className="hint grow">{machine ? "Runs only on the machine you picked." : "Runs on the best free machine. If it goes offline, the job moves on its own."}</span>
          <button className="btn" onClick={onClose}>Cancel</button>
          <button className="btn primary" disabled={busy || !text.trim() || !portsOk} onClick={send}>{busy ? <span className="spin" /> : <Icon name="send" size={14} />}Send</button>
        </>
      }
    >
      <div className="seg" role="tablist" style={{ alignSelf: "flex-start" }}>
        <button role="tab" aria-selected={mode === "command"} className={mode === "command" ? "on" : ""} onClick={() => setMode("command")}><Icon name="terminal" size={13} /> Run a command</button>
        <button role="tab" aria-selected={mode === "agent"} className={mode === "agent" ? "on" : ""} onClick={() => setMode("agent")}><Icon name="spark" size={13} /> Ask an agent</button>
      </div>

      {mode === "command" ? (
        <div className="field">
          <label htmlFor="cmd">Command</label>
          <input id="cmd" className="input mono" placeholder="npm test" value={command} onChange={(e) => setCommand(e.target.value)} autoFocus
            onKeyDown={(e) => e.key === "Enter" && command.trim() && !busy && send()} />
          <span className="hint">Output streams back here, with the same exit code as if you ran it yourself.</span>
          <label htmlFor="ports" style={{ marginTop: 8 }}>Open ports here <span className="faint" style={{ fontWeight: 400 }}>(optional)</span></label>
          <input id="ports" className="input mono" placeholder="3000" value={ports} onChange={(e) => setPorts(e.target.value)} />
          <span className="hint">{portsOk && portList.length ? `While it runs, open http://localhost:${portList[0]} on this Mac to reach the server it starts.` : "For a dev server or preview: the command serves a port there, you open it on this Mac."}</span>
        </div>
      ) : (
        <div className="field">
          <label htmlFor="prompt">What should the agent do?</label>
          <textarea id="prompt" className="textarea" placeholder="Fix the flaky auth test and explain the cause." value={prompt} onChange={(e) => setPrompt(e.target.value)} autoFocus />
          <span className="hint">The agent can't deploy, publish or push from a borrowed machine. It lists those steps for you instead.</span>
        </div>
      )}

      <div className="field">
        <div className="row">
          <span className="label grow">Project files</span>
          <label className="row hint" style={{ gap: 8 }}>
            Send my files
            <input type="checkbox" checked={sendFiles} onChange={(e) => setSendFiles(e.target.checked)} />
          </label>
        </div>
        {sendFiles ? (
          <div className="row">
            <div className="input mono ellipsis" style={{ display: "flex", alignItems: "center" }} title={folder ?? ""}>{folder ?? <span className="faint">No folder chosen</span>}</div>
            <button className="btn" onClick={async () => { const f = await api.pickFolder(); if (f) setFolder(f); }}><Icon name="folder" size={14} />Choose…</button>
          </div>
        ) : null}
        <span className="hint">
          {sendFiles
            ? "A copy of the git project is sent; files in .gitignore (like .env) stay on your Mac."
            : "Nothing is sent. Use this when the code is already on that machine."}
        </span>
      </div>

      <div className="row" style={{ alignItems: "flex-start", gap: 12 }}>
        <div className="field grow">
          <label htmlFor="machine">Where</label>
          <select id="machine" className="select" value={machine} onChange={(e) => setMachine(e.target.value)}>
            <option value="">Any free machine</option>
            {machines.map((m) => (
              <option key={m.id} value={m.id}>{m.name} ({m.user}){machineState(m) === "sharing" ? "" : " · busy now"}</option>
            ))}
          </select>
        </div>
        {mode === "agent" && (
          <div className="field" style={{ width: 150 }}>
            <label htmlFor="cli">Agent</label>
            <select id="cli" className="select" value={cli} onChange={(e) => setCli(e.target.value)}>
              <option value="claude">Claude Code</option>
              <option value="codex">Codex</option>
              <option value="gemini">Gemini CLI</option>
              <option value="cursor-agent">Cursor</option>
            </select>
          </div>
        )}
      </div>

      <div className="field">
        <label htmlFor="collect">Also bring back <span className="faint" style={{ fontWeight: 400 }}>(optional)</span></label>
        <input id="collect" className="input mono" placeholder="app/build/outputs/**/*.apk" value={collect} onChange={(e) => setCollect(e.target.value)} />
        <span className="hint">Logs and files the job creates always come back. List build outputs here that .gitignore would skip; separate several with commas.</span>
      </div>

      {mode === "agent" && (
        <div className="field">
          <label htmlFor="login">Whose AI account pays</label>
          <select id="login" className="select" value={login} onChange={(e) => setLogin(e.target.value as Login)}>
            {Object.entries(loginLabels).map(([id, l]) => <option key={id} value={id}>{l.label}</option>)}
          </select>
          <span className="hint">{loginLabels[login]?.hint}</span>
        </div>
      )}

      {error && <div className="banner bad">{error}</div>}
    </Modal>
  );
}

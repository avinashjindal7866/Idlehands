import { ReactNode, createContext, useCallback, useContext, useEffect, useState } from "react";
import type { Job, JobStatus, Machine } from "./api";

// ---------- icons (1.6px strokes, 16px) ----------
const paths: Record<string, ReactNode> = {
  home: <path d="M2.5 7.2 8 2.8l5.5 4.4V13a.8.8 0 0 1-.8.8H9.8V10H6.2v3.8H3.3a.8.8 0 0 1-.8-.8Z" />,
  jobs: <><rect x="2.5" y="3" width="11" height="10" rx="2" /><path d="m5 6.5 2 1.6-2 1.6M8.6 10h2.4" /></>,
  team: <><circle cx="6" cy="5.6" r="2.2" /><path d="M2.2 13c.4-2.2 1.9-3.4 3.8-3.4s3.4 1.2 3.8 3.4" /><circle cx="11.3" cy="6.3" r="1.7" /><path d="M10.6 9.7c1.6-.2 2.9.7 3.3 2.6" /></>,
  settings: <><circle cx="8" cy="8" r="2.1" /><path d="M8 1.8v1.6M8 12.6v1.6M3.6 3.6l1.1 1.1M11.3 11.3l1.1 1.1M1.8 8h1.6M12.6 8h1.6M3.6 12.4l1.1-1.1M11.3 4.7l1.1-1.1" /></>,
  plus: <path d="M8 3v10M3 8h10" />,
  send: <path d="M2.5 8 13.5 2.8 10.8 13.4 8 9.2Zm5.5 1.2 5.5-6.4" />,
  pause: <path d="M5.5 3.5v9M10.5 3.5v9" />,
  play: <path d="M5 3.2v9.6L12.6 8Z" />,
  laptop: <><rect x="3" y="3.5" width="10" height="7" rx="1.2" /><path d="M1.8 12.5h12.4" /></>,
  server: <><rect x="2.5" y="2.8" width="11" height="4.4" rx="1.2" /><rect x="2.5" y="8.8" width="11" height="4.4" rx="1.2" /><path d="M5 5h.01M5 11h.01" /></>,
  terminal: <path d="m3.5 5 3 3-3 3M8 11.5h4.5" />,
  spark: <path d="M8 2.2 9.3 6.7 13.8 8 9.3 9.3 8 13.8 6.7 9.3 2.2 8 6.7 6.7Z" />,
  check: <path d="m3.3 8.4 3 3 6.4-6.8" />,
  x: <path d="m4 4 8 8M12 4l-8 8" />,
  copy: <><rect x="5.3" y="5.3" width="8" height="8" rx="1.6" /><path d="M10.7 5.3V3.8c0-.9-.7-1.6-1.6-1.6H3.8c-.9 0-1.6.7-1.6 1.6v5.3c0 .9.7 1.6 1.6 1.6h1.5" /></>,
  folder: <path d="M2.2 4.4c0-.7.5-1.2 1.2-1.2h2.9l1.4 1.5h4.9c.7 0 1.2.5 1.2 1.2v6.2c0 .7-.5 1.2-1.2 1.2H3.4c-.7 0-1.2-.5-1.2-1.2Z" />,
  shield: <path d="M8 1.8 13 3.6v4c0 3.1-2.1 5.4-5 6.6-2.9-1.2-5-3.5-5-6.6v-4Z" />,
  box: <><path d="M2.6 4.9 8 2.2l5.4 2.7v6.2L8 13.8l-5.4-2.7Z" /><path d="M2.6 4.9 8 7.6l5.4-2.7M8 7.6v6.2" /></>,
  key: <><circle cx="5.2" cy="10.8" r="2.6" /><path d="m7.1 9 5.4-5.4M10.6 5.5l1.6 1.6" /></>,
  link: <path d="M6.6 9.4 9.4 6.6M7.3 4.2 8.5 3a2.6 2.6 0 0 1 3.7 3.7l-1.2 1.2M8.7 11.8 7.5 13a2.6 2.6 0 0 1-3.7-3.7l1.2-1.2" />,
  wifi: <path d="M2 6.3a8.6 8.6 0 0 1 12 0M4.2 8.6a5.4 5.4 0 0 1 7.6 0M6.4 10.9a2.2 2.2 0 0 1 3.2 0M8 13.2h.01" />,
  chat: <path d="M2.8 3.4h10.4v7.2H8.6l-3 2.4v-2.4H2.8Z" />,
  arrow: <path d="M3 8h10M9 4l4 4-4 4" />,
  hand: <path d="M5.2 8.4V3.6a.9.9 0 0 1 1.8 0v3.6-4.4a.9.9 0 0 1 1.8 0v4.4-3.8a.9.9 0 0 1 1.8 0v4.4-2.6a.9.9 0 0 1 1.8 0v4.6c0 2.4-1.8 4.2-4.2 4.2-1.6 0-2.6-.7-3.5-1.9L3 9.3a.9.9 0 0 1 1.4-1.1Z" />,
  stop: <rect x="3.5" y="3.5" width="9" height="9" rx="2" />,
  out: <path d="M6.5 2.8H3.6c-.5 0-.8.3-.8.8v8.8c0 .5.3.8.8.8h2.9M10 5l3 3-3 3M13 8H6.5" />,
};

export function Icon({ name, size = 16, className }: { name: keyof typeof paths | string; size?: number; className?: string }) {
  return (
    <svg width={size} height={size} viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth={1.6} strokeLinecap="round" strokeLinejoin="round" className={className} aria-hidden>
      {paths[name]}
    </svg>
  );
}

export function Logo({ size = 20 }: { size?: number }) {
  return (
    <svg width={size} height={size} viewBox="262 180 500 500" fill="currentColor" aria-hidden>
      <g transform="translate(512 540)">
        <rect x="-178" y="-250" width="78" height="250" rx="39" />
        <rect x="-82" y="-312" width="78" height="312" rx="39" />
        <rect x="14" y="-282" width="78" height="282" rx="39" />
        <rect x="110" y="-214" width="78" height="214" rx="39" />
        <rect x="-178" y="-60" width="366" height="250" rx="110" />
        <rect x="-39" y="-210" width="78" height="220" rx="39" transform="translate(-130 110) rotate(-44)" />
      </g>
    </svg>
  );
}

// ---------- small pieces ----------
export function Switch({ on, onChange, label, disabled }: { on: boolean; onChange: (v: boolean) => void; label: string; disabled?: boolean }) {
  return <button type="button" role="switch" aria-checked={on} aria-label={label} disabled={disabled} className={`switch ${on ? "on" : ""}`} onClick={() => onChange(!on)} />;
}

export function Meter({ value, reserve, tone }: { value: number; reserve?: number; tone?: "ok" | "warn" | "bad" }) {
  const t = tone ?? (value > 90 ? "bad" : value > 70 ? "warn" : "ok");
  return (
    <div className={`meter ${t}`}>
      <i style={{ width: `${Math.max(2, Math.min(100, value))}%` }} />
      {reserve != null && <b style={{ left: `${100 - reserve}%` }} title="Above this line is kept for you" />}
    </div>
  );
}

export const avatarColor = (name: string) => {
  const hues = [228, 162, 28, 280, 340, 196, 120, 12];
  let h = 0;
  for (const c of name) h = (h * 31 + c.charCodeAt(0)) >>> 0;
  return `hsl(${hues[h % hues.length]} 62% 52%)`;
};

export function Avatar({ name }: { name: string }) {
  return <span className="avatar" style={{ background: avatarColor(name) }}>{name.slice(0, 1).toUpperCase()}</span>;
}

export function Modal({ title, icon, onClose, children, foot }: { title: string; icon?: string; onClose: () => void; children: ReactNode; foot?: ReactNode }) {
  useEffect(() => {
    const k = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", k);
    return () => window.removeEventListener("keydown", k);
  }, [onClose]);
  return (
    <div className="scrim" onMouseDown={(e) => e.target === e.currentTarget && onClose()}>
      <div className="modal" role="dialog" aria-modal aria-label={title}>
        <div className="modal-head">
          {icon && <span className="choice-ic" style={{ color: "var(--accent)" }}><Icon name={icon} size={18} /></span>}
          <h2 className="grow">{title}</h2>
          <button className="btn ghost small" onClick={onClose} aria-label="Close"><Icon name="x" /></button>
        </div>
        <div className="modal-body">{children}</div>
        {foot && <div className="modal-foot">{foot}</div>}
      </div>
    </div>
  );
}

// ---------- toasts ----------
type Toast = { text: string; bad?: boolean } | null;
const ToastCtx = createContext<(text: string, bad?: boolean) => void>(() => {});
export const useToast = () => useContext(ToastCtx);
export function ToastHost({ children }: { children: ReactNode }) {
  const [t, setT] = useState<Toast>(null);
  const show = useCallback((text: string, bad?: boolean) => {
    setT({ text, bad });
    window.setTimeout(() => setT((cur) => (cur?.text === text ? null : cur)), bad ? 6000 : 2600);
  }, []);
  return (
    <ToastCtx.Provider value={show}>
      {children}
      {t && <div className={`toast ${t.bad ? "bad" : ""}`} role="status">{t.text}</div>}
    </ToastCtx.Provider>
  );
}

export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}

// ---------- formatting ----------
export function ago(ms: number): string {
  const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
  if (s < 45) return "just now";
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min ago`;
  const h = Math.round(m / 60);
  if (h < 24) return `${h} h ago`;
  return `${Math.round(h / 24)} d ago`;
}

export function duration(ms: number): string {
  const s = Math.max(0, Math.round(ms / 1000));
  if (s < 60) return `${s}s`;
  const m = Math.floor(s / 60);
  if (m < 60) return `${m}m ${String(s % 60).padStart(2, "0")}s`;
  return `${Math.floor(m / 60)}h ${String(m % 60).padStart(2, "0")}m`;
}

export function clock(ms: number): string {
  return new Date(ms).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit", hour12: false });
}

export function jobTitle(j: Job): string {
  const k = j.spec.kind;
  const t = k.type === "command" ? k.command : k.prompt;
  return t.split("\n")[0] || j.id;
}

export const statusInfo: Record<JobStatus, { label: string; tone: string }> = {
  queued: { label: "Waiting", tone: "off" },
  running: { label: "Running", tone: "run" },
  waiting_confirm: { label: "Needs your OK", tone: "warn" },
  done: { label: "Done", tone: "ok" },
  failed: { label: "Failed", tone: "bad" },
  cancelled: { label: "Cancelled", tone: "off" },
};

export function StatusPill({ s }: { s: JobStatus }) {
  const i = statusInfo[s];
  return <span className={`pill ${i.tone}`}>{s === "running" && <span className="dot run" />}{i.label}</span>;
}

export type MachineState = "sharing" | "busy" | "paused" | "offline";
export function machineState(m: Machine): MachineState {
  if (!m.online) return "offline";
  if (m.telemetry.paused) return "paused";
  return m.available ? "sharing" : "busy";
}
export const machineStateInfo: Record<MachineState, { label: string; tone: string; dot: string }> = {
  sharing: { label: "Free to help", tone: "ok", dot: "ok" },
  busy: { label: "Owner is busy", tone: "warn", dot: "warn" },
  paused: { label: "Paused", tone: "off", dot: "" },
  offline: { label: "Offline", tone: "off", dot: "" },
};

export const loginLabels: Record<string, { label: string; hint: string }> = {
  host_account: { label: "Their AI account", hint: "Uses the Claude login on the machine that runs it, if its owner allows you" },
  byo_api_key: { label: "My API key", hint: "Your ANTHROPIC_API_KEY, sealed so only that machine can read it, for this job only" },
  org_key: { label: "Company key", hint: "The organization key set up on that machine" },
  requester_login: { label: "My login on that machine", hint: "A separate profile you signed into on that machine once" },
};

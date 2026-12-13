import type { Level } from "../api";
import { Icon } from "../ui";

export const levels: { id: Level; icon: string; title: string; text: string; tag?: string }[] = [
  { id: "L2", icon: "shield", title: "Safe", tag: "Recommended", text: "Jobs run as a separate hidden user. They can't see your files, passwords or keychain." },
  { id: "L1", icon: "box", title: "Container", text: "Jobs run inside Docker. Strongest walls, but needs Docker and can't run Claude Code." },
  { id: "L3", icon: "key", title: "Full access", text: "Jobs run as you, with your apps and files. Only for computers that are all yours." },
];

export default function LevelPicker({ value, onChange }: { value: Level; onChange: (l: Level) => void }) {
  return (
    <div className="levels" role="radiogroup" aria-label="How jobs run on this computer" style={{ padding: 0 }}>
      {levels.map((l) => (
        <button key={l.id} type="button" role="radio" aria-checked={value === l.id} className={`level ${value === l.id ? "on" : ""}`} onClick={() => onChange(l.id)}>
          <div className="row" style={{ gap: 8 }}>
            <Icon name={l.icon} />
            <h3>{l.title}</h3>
            {l.tag && <span className="tag" style={{ marginLeft: "auto" }}>{l.tag}</span>}
          </div>
          <p>{l.text}</p>
        </button>
      ))}
    </div>
  );
}

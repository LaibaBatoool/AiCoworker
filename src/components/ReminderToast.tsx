// In-app copy of a reminder notification. The backend's reminder thread
// emits "reminder-fired" at the same time as the Windows notification, so
// the reminder is visible even if Windows notifications are off (Focus
// assist / Do not disturb) or the dev build's toast goes to PowerShell.
import { useEffect, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import "./remindertoast.css";

interface Fired { id: number; title: string; body: string }

export default function ReminderToast() {
  const [items, setItems] = useState<Fired[]>([]);
  useEffect(() => {
    let stop: (() => void) | undefined;
    let n = 0;
    listen<{ title: string; body: string }>("reminder-fired", (e) => {
      const item = { id: ++n, title: e.payload.title, body: e.payload.body };
      setItems((cur) => [...cur.slice(-3), item]);
      setTimeout(() => setItems((cur) => cur.filter((x) => x.id !== item.id)), 60_000);
    }).then((u) => (stop = u));
    return () => stop?.();
  }, []);
  if (!items.length) return null;
  return (
    <div className="rt-stack" role="status" aria-live="polite">
      {items.map((it) => {
        const [first, ...rest] = it.body.split("\n");
        return (
          <div key={it.id} className="rt-toast">
            <div className="rt-head"><span>{it.title}</span><button aria-label="Dismiss" onClick={() => setItems((c) => c.filter((x) => x.id !== it.id))}>×</button></div>
            <div className="rt-text">{first}</div>
            {rest.map((l, i) => <div key={i} className="rt-sub">{l}</div>)}
          </div>
        );
      })}
    </div>
  );
}

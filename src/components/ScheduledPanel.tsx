// "Scheduled tasks" box at the top of the History view: goals the agent runs
// by itself (tools/schedules.rs). Pause / resume / delete are the user's own
// buttons (no agent involved). Creating one goes through the agent's
// schedule_task tool, which needs the user's approval.
import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";

interface Task {
  id: number;
  goal: string;
  repeat: string;
  status: string;
  next_run: string | null;
  workspace: string;
  runs: number;
  last_run?: string;
  last_result?: string;
  last_history_id?: number;
}

const RESULT: Record<string, { label: string; cls: string }> = {
  done: { label: "✓ done", cls: "ok" },
  needed_approval: { label: "⏸ needed your approval", cls: "warn" },
  stopped: { label: "stopped itself", cls: "warn" },
  error: { label: "error", cls: "bad" },
  missed: { label: "skipped (app was closed)", cls: "muted" },
};
const REPEAT: Record<string, string> = { none: "once", daily: "every day", weekdays: "weekdays", weekly: "every week" };
const shortWs = (w: string) => w.replace(/^\\\\\?\\/, "").split(/[\\/]/).filter(Boolean).pop() ?? w;

export default function ScheduledPanel({ onOpenRun }: { onOpenRun: (id: number) => void }) {
  const [tasks, setTasks] = useState<Task[]>([]);
  const [err, setErr] = useState<string | null>(null);
  const [sure, setSure] = useState<number | null>(null);

  async function load() {
    try {
      const r = await invoke<{ tasks: Task[] }>("list_schedules_ui");
      setTasks(r.tasks);
      setErr(null);
    } catch (e) {
      setErr(String(e));
    }
  }
  useEffect(() => {
    load();
    const t = setInterval(load, 30_000);
    return () => clearInterval(t);
  }, []);

  async function act(id: number, action: string) {
    if (action === "delete" && sure !== id) {
      setSure(id);
      setTimeout(() => setSure((s) => (s === id ? null : s)), 4000);
      return;
    }
    setSure(null);
    try {
      await invoke("schedule_action_ui", { id, action });
    } catch (e) {
      setErr(String(e));
    }
    load();
  }

  if (err) return <div className="hv-err">Couldn't read the scheduled tasks: {err}</div>;
  const visible = tasks.filter((t) => t.status !== "done" || t.last_history_id);
  if (!visible.length) {
    return <div className="sp-empty">⏰ No scheduled tasks. Ask the agent something like “every weekday at 8:00, summarise the inbox folder into today.md”.</div>;
  }
  return (
    <div className="sp">
      <div className="sp-title">⏰ Scheduled tasks <span className="sp-sub">run by themselves while the app is open · anything that needs approval is declined automatically</span></div>
      {visible.map((t) => {
        const res = t.last_result ? RESULT[t.last_result] ?? { label: t.last_result, cls: "muted" } : null;
        return (
          <div key={t.id} className={`sp-row ${t.status}`}>
            <div className="sp-main">
              <div className="sp-goal" title={t.goal}>{t.goal}</div>
              <div className="sp-meta">
                <span className="sp-chip">{REPEAT[t.repeat] ?? t.repeat}</span>
                {t.status === "active" && t.next_run && <span>next: {t.next_run}</span>}
                {t.status === "paused" && <span className="sp-paused">paused</span>}
                {t.status === "done" && <span>finished</span>}
                <span className="sp-ws">📁 {shortWs(t.workspace)}</span>
                {res && <span className={`sp-res ${res.cls}`}>last: {res.label}{t.last_run ? ` (${t.last_run})` : ""}</span>}
              </div>
            </div>
            <div className="sp-btns">
              {t.last_history_id && <button className="hv-btn" onClick={() => onOpenRun(t.last_history_id!)}>Last run</button>}
              {t.status === "active" && <button className="hv-btn" onClick={() => act(t.id, "pause")}>Pause</button>}
              {t.status === "paused" && <button className="hv-btn" onClick={() => act(t.id, "resume")}>Resume</button>}
              <button className={`hv-btn ${sure === t.id ? "sp-danger" : ""}`} onClick={() => act(t.id, "delete")}>{sure === t.id ? "Sure?" : "Delete"}</button>
            </div>
          </div>
        );
      })}
    </div>
  );
}

// Run history: every goal run in the app, from the SQLite store (store.rs `runs` table).
// Totals at the top, the runs on the left, one run's details on the right:
// its answer, what it cost, the audit-log actions it made, and its replay.
import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import Markdown from "./Markdown";
import ScheduledPanel from "./ScheduledPanel";
import "./history.css";

interface RunRow {
  id: number;
  started_unix: number;
  ended_unix: number | null;
  workspace: string;
  goal: string;
  model: string;
  status: string;
  answer: string;
  tool_calls: number;
  tool_errors: number;
  approvals_asked: number;
  approvals_given: number;
  api_calls: number;
  prompt_tokens: number;
  completion_tokens: number;
  total_tokens: number;
  active_ms: number;
  recording: string;
}

interface AuditRow {
  id: number;
  timestamp_unix: number;
  tier: string;
  action: string;
  success: boolean;
  detail: string;
}

interface Props {
  workspaceRoot: string;
  running: boolean;
  onReplay: (file: string) => void;
  onUseGoal: (goal: string) => void;
}

const STATUS: Record<string, { label: string; cls: string }> = {
  done: { label: "Done", cls: "ok" },
  stopped: { label: "Stopped itself", cls: "warn" },
  error: { label: "Error", cls: "bad" },
  declined: { label: "Declined", cls: "muted" },
  interrupted: { label: "Interrupted", cls: "muted" },
  waiting: { label: "Waiting for approval", cls: "live" },
  running: { label: "Running", cls: "live" },
};
const statusOf = (s: string) => STATUS[s] ?? { label: s, cls: "muted" };

const shortModel = (m: string) => m.split(" → ").map((x) => x.replace(/^openai\//, "").replace(/^qwen\//, "")).join(" → ");
const shortWs = (w: string) => w.replace(/^\\\\\?\\/, "").split(/[\\/]/).filter(Boolean).pop() ?? w;

function fmtWhen(unix: number): string {
  const d = new Date(unix * 1000);
  const now = new Date();
  const time = d.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
  const day = (x: Date) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const diff = Math.round((day(now) - day(d)) / 86400000);
  if (diff === 0) return `Today ${time}`;
  if (diff === 1) return `Yesterday ${time}`;
  return `${d.toLocaleDateString([], { day: "numeric", month: "short" })} ${time}`;
}

function fmtMs(ms: number): string {
  if (ms < 1000) return `${ms} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(s < 10 ? 1 : 0)} s`;
  return `${Math.floor(s / 60)} min ${Math.round(s % 60)} s`;
}

const fmtTok = (n: number) => (n >= 10000 ? `${(n / 1000).toFixed(0)}k` : n >= 1000 ? `${(n / 1000).toFixed(1)}k` : `${n}`);
const clock = (unix: number) => new Date(unix * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", second: "2-digit" });

export default function HistoryView({ workspaceRoot, running, onReplay, onUseGoal }: Props) {
  const [scope, setScope] = useState<"workspace" | "all">(workspaceRoot.trim() ? "workspace" : "all");
  const [runs, setRuns] = useState<RunRow[]>([]);
  const [err, setErr] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [selected, setSelected] = useState<number | null>(null);
  const [actions, setActions] = useState<AuditRow[] | null>(null);
  const [filter, setFilter] = useState("");

  async function load() {
    setLoading(true);
    try {
      const ws = scope === "all" ? "" : workspaceRoot;
      const rows = await invoke<RunRow[]>("list_runs_tool", { workspaceRoot: ws, limit: 300 });
      setRuns(rows);
      setErr(null);
      if (rows.length && (selected == null || !rows.some((r) => r.id === selected))) setSelected(rows[0].id);
    } catch (e) {
      setErr(String(e));
      setRuns([]);
    } finally {
      setLoading(false);
    }
  }

  // reload on scope change and whenever a run ends
  useEffect(() => {
    load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [scope, workspaceRoot, running]);

  useEffect(() => {
    if (selected == null) { setActions(null); return; }
    let cancelled = false;
    setActions(null);
    invoke<AuditRow[]>("run_actions_tool", { runId: selected })
      .then((a) => { if (!cancelled) setActions(a); })
      .catch(() => { if (!cancelled) setActions([]); });
    return () => { cancelled = true; };
  }, [selected, runs]);

  const shown = useMemo(() => {
    const q = filter.trim().toLowerCase();
    return q ? runs.filter((r) => r.goal.toLowerCase().includes(q) || r.answer.toLowerCase().includes(q)) : runs;
  }, [runs, filter]);

  const totals = useMemo(() => {
    const ended = runs.filter((r) => !["running", "waiting"].includes(r.status));
    const done = ended.filter((r) => r.status === "done").length;
    const tokens = runs.reduce((a, r) => a + r.total_tokens, 0);
    const asked = runs.reduce((a, r) => a + r.approvals_asked, 0);
    const given = runs.reduce((a, r) => a + r.approvals_given, 0);
    const active = ended.length ? ended.reduce((a, r) => a + r.active_ms, 0) / ended.length : 0;
    return { n: runs.length, ended: ended.length, done, tokens, asked, given, active };
  }, [runs]);

  const run = runs.find((r) => r.id === selected) ?? null;

  return (
    <div className="hv">
      <div className="hv-head">
        <div>
          <h2 className="hv-title">Run history</h2>
          <div className="hv-sub">Every goal you run is saved here, with what it did and what it cost.</div>
        </div>
        <div className="hv-controls">
          <div className="hv-seg">
            <button className={scope === "workspace" ? "on" : ""} disabled={!workspaceRoot.trim()} onClick={() => setScope("workspace")} title={workspaceRoot || "Pick a workspace in Cowork first"}>
              This workspace
            </button>
            <button className={scope === "all" ? "on" : ""} onClick={() => setScope("all")}>All workspaces</button>
          </div>
          <button className="hv-btn" onClick={load} disabled={loading}>{loading ? "Loading…" : "Refresh"}</button>
        </div>
      </div>

      {err && <div className="hv-err">Couldn't read the history: {err}</div>}

      <ScheduledPanel onOpenRun={(id) => { setScope("all"); setSelected(id); }} />

      {!err && (
        <div className="hv-tiles">
          <Tile label="Runs" value={`${totals.n}`} sub={scope === "all" ? "all workspaces" : shortWs(workspaceRoot)} />
          <Tile label="Finished as done" value={totals.ended ? `${Math.round((100 * totals.done) / totals.ended)}%` : "–"} sub={`${totals.done} of ${totals.ended} ended runs`} />
          <Tile label="Approvals" value={`${totals.given} / ${totals.asked}`} sub="given / asked" />
          <Tile label="Tokens" value={fmtTok(totals.tokens)} sub={totals.n ? `${fmtTok(Math.round(totals.tokens / totals.n))} per run` : ""} />
          <Tile label="Agent time" value={totals.ended ? fmtMs(Math.round(totals.active)) : "–"} sub="average per run" />
        </div>
      )}

      {!err && runs.length === 0 && !loading && (
        <div className="hv-empty">
          No runs yet{scope === "workspace" ? " in this workspace" : ""}. Run a goal in Cowork and it will appear here.
        </div>
      )}

      {runs.length > 0 && (
        <div className="hv-body">
          <div className="hv-list">
            <input className="hv-search" placeholder="Search goals and answers…" value={filter} onChange={(e) => setFilter(e.target.value)} />
            {shown.map((r) => {
              const st = statusOf(r.status);
              return (
                <button key={r.id} className={`hv-item ${r.id === selected ? "sel" : ""}`} onClick={() => setSelected(r.id)}>
                  <div className="hv-item-top">
                    <span className={`hv-dot ${st.cls}`} />
                    <span className="hv-goal">{r.goal || "(no goal)"}</span>
                  </div>
                  <div className="hv-meta">
                    <span>{fmtWhen(r.started_unix)}</span>
                    <span className={`hv-st ${st.cls}`}>{st.label}</span>
                    <span>{r.tool_calls} tool{r.tool_calls === 1 ? "" : "s"}{r.tool_errors ? ` · ${r.tool_errors} err` : ""}</span>
                    <span>{fmtTok(r.total_tokens)} tok</span>
                    {r.recording && <span title="has a replay">▶</span>}
                  </div>
                </button>
              );
            })}
            {shown.length === 0 && <div className="hv-muted hv-pad">No run matches "{filter}".</div>}
          </div>

          {run && (
            <div className="hv-detail">
              <div className="hv-d-top">
                <span className={`hv-badge ${statusOf(run.status).cls}`}>{statusOf(run.status).label}</span>
                <span className="hv-muted">
                  {fmtWhen(run.started_unix)}
                  {scope === "all" && <> · {shortWs(run.workspace)}</>}
                </span>
              </div>
              <div className="hv-d-goal">{run.goal}</div>
              <div className="hv-d-actions">
                {run.recording && (
                  <button className="hv-btn primary" disabled={running} onClick={() => onReplay(run.recording)} title={running ? "Wait for the current run to finish" : ""}>
                    ▶ Watch replay
                  </button>
                )}
                <button className="hv-btn" disabled={running} onClick={() => onUseGoal(run.goal)}>↻ Run this goal again</button>
              </div>

              <div className="hv-stats">
                <Stat k="Model" v={shortModel(run.model)} />
                <Stat k="Agent time" v={fmtMs(run.active_ms)} />
                <Stat k="Wall time" v={run.ended_unix ? fmtMs((run.ended_unix - run.started_unix) * 1000) : "–"} />
                <Stat k="Tool calls" v={`${run.tool_calls}${run.tool_errors ? ` (${run.tool_errors} failed)` : ""}`} />
                <Stat k="Approvals" v={`${run.approvals_given} given / ${run.approvals_asked} asked`} />
                <Stat k="Model calls" v={`${run.api_calls}`} />
                <Stat k="Tokens" v={`${run.total_tokens.toLocaleString()} (${run.prompt_tokens.toLocaleString()} in, ${run.completion_tokens.toLocaleString()} out)`} />
              </div>

              {run.answer && (
                <div className="hv-section">
                  <div className="hv-h">{run.status === "done" ? "Answer" : "How it ended"}</div>
                  <Markdown className="hv-answer" text={run.answer} />
                </div>
              )}

              <div className="hv-section">
                <div className="hv-h">Actions in the audit log</div>
                {actions == null && <div className="hv-muted">Loading…</div>}
                {actions && actions.length === 0 && <div className="hv-muted">Nothing was changed: this run only read things (reads are not logged).</div>}
                {actions && actions.length > 0 && (
                  <table className="hv-table">
                    <tbody>
                      {actions.map((a) => (
                        <tr key={a.id} className={a.action === "AUDIT_TAMPER_DETECTED" ? "alert" : ""}>
                          <td className="hv-nowrap hv-muted">{clock(a.timestamp_unix)}</td>
                          <td><span className={`as-tier as-tier-${a.tier}`}>{a.tier}</span></td>
                          <td className="hv-act">
                            {a.action}
                            {!a.success && a.detail && <div className="hv-fail">{a.detail.slice(0, 300)}</div>}
                          </td>
                          <td className="hv-nowrap">{a.success ? "✓" : "✗"}</td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}
              </div>
            </div>
          )}
        </div>
      )}
    </div>
  );
}

function Tile({ label, value, sub }: { label: string; value: string; sub: string }) {
  return (
    <div className="hv-tile">
      <div className="hv-tile-label">{label}</div>
      <div className="hv-tile-value">{value}</div>
      <div className="hv-tile-sub">{sub}</div>
    </div>
  );
}

function Stat({ k, v }: { k: string; v: string }) {
  return (
    <div className="hv-stat">
      <div className="hv-stat-k">{k}</div>
      <div className="hv-stat-v">{v}</div>
    </div>
  );
}

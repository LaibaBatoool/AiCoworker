// Live Run view: shows the agent working in real time.
// - left:   step timeline (each tool call appears as it starts, with its real safety tier)
// - middle: live "stage" — the file being typed, the sheet filling in, the doc being built,
//           the command running in a terminal...
// - right:  the workspace file tree; new / edited / deleted files light up
// Fed by the backend's "agent-event" stream (src-tauri/src/agent/events.rs).
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import "./liverun.css";
import Markdown, { markdownToHtml, MARKDOWN_REPORT_CSS } from "./Markdown";
import EmailStage, { emailTool, describeEmail, emailIcon } from "./EmailStage";
import CalendarStage, { calTool, describeCal, calIcon } from "./CalendarStage";
import NotesStage, { notesTool, describeNotes, notesIcon } from "./NotesStage";
import DesktopStage, { DESKTOP_TOOLS, describeDesktop, desktopIcon } from "./DesktopStage";
import ImageStage, { IMAGE_TOOLS, describeImage, imageIcon, Thumb } from "./ImageStage";
import VideoStage, { VIDEO_TOOLS, describeVideo, videoIcon } from "./VideoStage";

// ---------- types ----------
type AgentEvent =
  | { kind: "thinking"; step: number }
  | { kind: "tool_started"; call_id: string; name: string; arguments: any; tier: string }
  | { kind: "tool_finished"; call_id: string; name: string; ok: boolean; preview: string; duration_ms: number }
  | { kind: "needs_confirmation"; name: string; arguments: any }
  | { kind: "answer"; text: string }
  | { kind: "stopped"; reason: string }
  | { kind: "model_switched"; from: string; to: string; reason: string };

type CardStatus = "running" | "ok" | "error" | "waiting" | "declined";
interface Card {
  id: string;
  name: string;
  args: any;
  tier: string;
  status: CardStatus;
  preview: string;
  durationMs?: number;
}
type Phase = "idle" | "thinking" | "acting" | "waiting" | "done" | "stopped";

interface DirEntry {
  name: string;
  is_directory: boolean;
  size_bytes?: number;
  modified_unix_timestamp?: number;
}
interface SnapshotRecord { commit_hash: string; timestamp_unix: number; message: string }
interface FileInfo { isDir: boolean; size?: number; mtime?: number }
type FileMark = "new" | "edited" | "deleted" | undefined;

interface Props {
  goal: string;
  workspaceRoot: string;
  running: boolean;
  finalAnswer: string | null;
  status: string;
  pendingConfirmation: { tool_name: string; arguments: unknown } | null;
  onApprove: () => void;
  onDecline: () => void;
  /** Run-history id of the current goal; saved in the recording so History can link to it. */
  runId?: number | null;
  /** A recording the History view wants played. */
  replayFile?: string | null;
  onReplayHandled?: () => void;
}

// ---------- helpers ----------
const norm = (p: unknown) =>
  typeof p === "string" ? p.replace(/\\/g, "/").replace(/^(\.\/)+/, "").replace(/^\/+/, "").replace(/\/+$/, "") : "";

const SKIP_DIRS = new Set([".aicoworker", ".git", "node_modules", "target"]);
const MAX_TREE = 300;

async function scanWorkspace(root: string): Promise<Map<string, FileInfo>> {
  const out = new Map<string, FileInfo>();
  const queue: { rel: string; depth: number }[] = [{ rel: "", depth: 0 }];
  while (queue.length && out.size < MAX_TREE) {
    const { rel, depth } = queue.shift()!;
    let entries: DirEntry[] = [];
    try {
      entries = await invoke<DirEntry[]>("list_directory_tool", {
        workspaceRoot: root,
        relativePath: rel || ".",
        includeMetadata: true,
      });
    } catch {
      continue;
    }
    for (const e of entries) {
      if (SKIP_DIRS.has(e.name)) continue;
      const p = rel ? `${rel}/${e.name}` : e.name;
      out.set(p, { isDir: e.is_directory, size: e.size_bytes, mtime: e.modified_unix_timestamp });
      if (e.is_directory && depth < 4) queue.push({ rel: p, depth: depth + 1 });
    }
  }
  return out;
}

function pathsOf(name: string, args: any): string[] {
  if (!args || typeof args !== "object") return [];
  const keys = ["relative_path", "from_relative_path", "to_relative_path", "output_path", "destination", "archive_path"];
  const ps = keys.map((k) => norm(args[k])).filter(Boolean);
  if (Array.isArray(args.input_paths)) ps.push(...args.input_paths.map(norm));
  return name === "list_directory" ? [] : ps;
}

function shortName(p: string) {
  const parts = norm(p).split("/");
  return parts[parts.length - 1] || p;
}

function describe(name: string, a: any): string {
  const p = norm(a?.relative_path) || "the workspace";
  switch (name) {
    case "write_file": return `Writing ${p}`;
    case "edit_file": return `Editing ${p}`;
    case "read_file": return `Reading ${p}`;
    case "create_docx": return `Building Word doc ${p}`;
    case "read_docx": return `Reading Word doc ${p}`;
    case "edit_docx": {
      const n = Array.isArray(a?.operations) ? a.operations.length : 0;
      return `Editing Word doc ${p} (${n} change${n === 1 ? "" : "s"})`;
    }
    case "create_xlsx": return `Building spreadsheet ${p}`;
    case "edit_xlsx": {
      const n = Array.isArray(a?.operations) ? a.operations.length : 0;
      return `Editing spreadsheet ${p} (${n} change${n === 1 ? "" : "s"})`;
    }
    case "read_spreadsheet": return `Reading spreadsheet ${p}`;
    case "analyze_data": return a?.describe ? `Profiling the columns of ${p}` : `Analysing ${p}`;
    case "find_duplicates": return `Looking for duplicate files in ${p || "the workspace"}`;
    case "folder_sizes": return `Measuring what takes space in ${p || "the workspace"}`;
    case "bulk_rename": return `${a?.dry_run ? "Previewing" : "Renaming"} files in ${p}`;
    case "organize_files": return `${a?.dry_run ? "Planning how to sort" : "Sorting"} ${p} by ${a?.by ?? "type"}`;
    case "make_chart": return `Drawing a ${a?.chart_type ?? "bar"} chart from ${p}`;
    case "create_pptx": {
      const n = Array.isArray(a?.slides) ? a.slides.length : 0;
      return `Building slide deck ${p} (${n} slide${n === 1 ? "" : "s"})`;
    }
    case "read_pptx": return `Reading slide deck ${p}`;
    case "edit_pptx": {
      const n = Array.isArray(a?.operations) ? a.operations.length : 0;
      return `Editing slide deck ${p} (${n} change${n === 1 ? "" : "s"})`;
    }
    case "list_directory": return `Looking inside ${p}`;
    case "search_files": return `Searching for ${a?.name_pattern || a?.content_pattern || "files"}`;
    case "get_file_metadata": return `Checking ${p}`;
    case "create_directory": return `Creating folder ${p}`;
    case "delete_file": return `Deleting ${p}`;
    case "move_rename": return `Moving ${norm(a?.from_relative_path)} → ${norm(a?.to_relative_path)}`;
    case "execute_command": return `Running: ${a?.command ?? ""}`;
    case "fetch_url": return `Opening ${a?.url ?? "a web page"}`;
    case "web_search": return `Searching the web for “${a?.query ?? ""}”`;
    case "set_reminder": return `Setting a reminder: “${a?.text ?? ""}” (${a?.when ?? ""}${a?.repeat && a.repeat !== "none" ? `, ${a.repeat}` : ""})`;
    case "list_reminders": return "Checking your reminders";
    case "schedule_task": return `Scheduling: “${a?.goal ?? ""}” (${a?.when ?? ""}${a?.repeat && a.repeat !== "none" ? `, ${a.repeat}` : ""})`;
    case "list_scheduled_tasks": return "Checking the scheduled tasks";
    case "update_scheduled_task": return `${String(a?.action ?? "Updating").replace(/^./, (c: string) => c.toUpperCase())} scheduled task #${a?.id ?? "?"}`;
    case "cancel_reminder": return `Cancelling reminder #${a?.id ?? "?"}`;
    case "convert_to_pdf": return `Converting ${p} to PDF`;
    case "create_pdf": return `Making PDF ${norm(a?.output_relative_path)}${a?.source_relative_path ? ` from ${norm(a.source_relative_path)}` : ""}`;
    case "stamp_pdf": return `Adding ${[a?.page_numbers ? "page numbers" : "", a?.watermark ? `“${a.watermark}” watermark` : ""].filter(Boolean).join(" and ") || "a stamp"} to ${p}`;
    case "rotate_pdf_pages": return `Turning ${a?.pages ? `pages ${a.pages}` : "every page"} of ${p} by ${a?.degrees ?? 90}°`;
    case "split_pdf": return `Splitting ${p}${a?.ranges ? ` into ${a.ranges.length} parts` : ` every ${a?.every_n_pages ?? 1} page(s)`}`;
    case "compress_pdf": return `Shrinking ${p} (${a?.level ?? "balanced"})`;
    case "git_commit": return `Committing: ${a?.message ?? ""}`;
    case "git_diff": return "Reviewing changes (git diff)";
    case "git_status": return "Checking git status";
    case "git_log": return "Reading git history";
    case "open_in_default_app": return `Opening ${p}`;
    case "request_tools": return `Loading the ${a?.group ?? ""} tools`;
    case "update_checklist": {
      const it = Array.isArray(a?.items) ? a.items : [];
      const d = it.filter((x: any) => x?.done).length;
      return d === 0 ? `Planning: ${it.length} item${it.length === 1 ? "" : "s"}` : `Checklist: ${d}/${it.length} done`;
    }
    case "plan_check": return a?.when === "start" ? "Asking for a plan first" : `No plan made — asking for one (${a?.files ?? 0} files touched)`;
    case "checklist_check": return Array.isArray(a?.open) && a.open.length ? `Checking the list: ${a.open.length} still open` : "Checking the checklist";
    case "claim_check": return Array.isArray(a?.missing) && a.missing.length ? `Checking claims: ${a.missing.join(", ")} missing` : "Checking the agent's claims";

    default:
      if (DESKTOP_TOOLS.includes(name)) return describeDesktop(name, a);
      if (IMAGE_TOOLS.includes(name)) return describeImage(name, a);
      if (VIDEO_TOOLS.includes(name)) return describeVideo(name, a);
      if (emailTool(name)) return describeEmail(emailTool(name)!, a);
      if (calTool(name)) return describeCal(calTool(name)!, a);
               if (notesTool(name)) return describeNotes(notesTool(name)!, a);
               if (name.startsWith("mcp__")) {
        const [, server, tool] = name.split("__");
        return `External tool ${tool} (${server})`;
      }
      return name.replace(/_/g, " ") + (a?.relative_path ? ` ${p}` : "");
  }
}

function icon(name: string): string {
  if (DESKTOP_TOOLS.includes(name)) return desktopIcon(name);
  if (IMAGE_TOOLS.includes(name)) return imageIcon(name);
  if (VIDEO_TOOLS.includes(name)) return videoIcon(name);
  if (emailTool(name)) return emailIcon(emailTool(name)!);
  if (calTool(name)) return calIcon(calTool(name)!);
       if (notesTool(name)) return notesIcon(notesTool(name)!);
       if (name.startsWith("mcp__")) return "🔌";
  const m: Record<string, string> = {
    write_file: "✍️", edit_file: "🩹", read_file: "📖", create_docx: "📝", read_docx: "📘", edit_docx: "✏️", create_xlsx: "📊", edit_xlsx: "🧮", create_pptx: "📽️", read_pptx: "📽️", edit_pptx: "🎞️",
    read_spreadsheet: "📊", analyze_data: "🧮", make_chart: "📈", find_duplicates: "👯", folder_sizes: "💽", bulk_rename: "🏷️", organize_files: "🗂️", list_directory: "📂", search_files: "🔎", get_file_metadata: "ℹ️",
    create_directory: "📁", delete_file: "🗑️", move_rename: "↪️", execute_command: "⌨️",
    fetch_url: "🌐", web_search: "🔎", set_reminder: "⏰", list_reminders: "⏰", cancel_reminder: "🔕", schedule_task: "🗓️", list_scheduled_tasks: "🗓️", update_scheduled_task: "🗓️", request_tools: "🧰", claim_check: "🔍", update_checklist: "📋", checklist_check: "☑️", plan_check: "🗒️", convert_to_pdf: "📄", git_commit: "🌿", git_diff: "🌿", git_status: "🌿", git_log: "🌿",
  };
  return m[name] ?? "🛠️";
}

const TIER_LABEL: Record<string, string> = {
  safe: "safe · read-only",
  mutating: "changes files · snapshotted",
  privileged: "needs your approval",
};

function fmtMs(ms?: number) {
  if (ms === undefined) return "";
  return ms < 1000 ? `${ms} ms` : `${(ms / 1000).toFixed(1)} s`;
}

// Types text out over ~1.5–2.5 s, whatever its length.
function useTypewriter(text: string, active = true) {
  const [n, setN] = useState(active ? 0 : text.length);
  useEffect(() => {
    if (!active) { setN(text.length); return; }
    setN(0);
    const step = Math.max(1, Math.ceil(text.length / 120));
    const t = setInterval(() => {
      setN((x) => {
        if (x + step >= text.length) { clearInterval(t); return text.length; }
        return x + step;
      });
    }, 16);
    return () => clearInterval(t);
  }, [text, active]);
  return { shown: text.slice(0, n), done: n >= text.length };
}

// ---------- stage previews ----------
function EditorStage({ path, content }: { path: string; content: string }) {
  const { shown, done } = useTypewriter(content);
  const lines = shown.split("\n");
  return (
    <div className="lr-window">
      <div className="lr-window-bar"><span className="lr-dots" /><span className="lr-tab">{shortName(path)}</span></div>
      <div className="lr-editor">
        {lines.map((l, i) => (
          <div className="lr-line" key={i}>
            <span className="lr-ln">{i + 1}</span>
            <span className="lr-code">{l}{i === lines.length - 1 && !done && <span className="lr-caret" />}</span>
          </div>
        ))}
      </div>
    </div>
  );
}

function DiffStage({ path, oldText, newText }: { path: string; oldText: string; newText: string }) {
  const { shown, done } = useTypewriter(newText);
  return (
    <div className="lr-window">
      <div className="lr-window-bar"><span className="lr-dots" /><span className="lr-tab">{shortName(path)} — edit</span></div>
      <div className="lr-editor">
        <pre className="lr-del">{oldText}</pre>
        <pre className="lr-add">{shown}{!done && <span className="lr-caret" />}</pre>
      </div>
    </div>
  );
}

const colName = (i: number) => {
  let s = "";
  for (i += 1; i > 0; i = Math.floor((i - 1) / 26)) s = String.fromCharCode(65 + ((i - 1) % 26)) + s;
  return s;
};

function cellText(v: any): { text: string; cls: string } {
  if (v === undefined || v === null) return { text: "", cls: "" };
  if (typeof v === "number") return { text: v.toLocaleString(), cls: "lr-num" };
  if (typeof v === "object" && v.formula) return { text: `=${String(v.formula).replace(/^=/, "")}`, cls: "lr-num lr-formula" };
  if (typeof v === "object" && v.date) return { text: String(v.date), cls: "lr-num" };
  if (typeof v === "object" && "text" in v) return { text: String(v.text), cls: "" };
  return { text: String(v), cls: "" };
}

function SheetStage({ args }: { args: any }) {
  // one-sheet form, or the first of "sheets"
  const all: any[] = Array.isArray(args?.sheets) && args.sheets.length ? args.sheets : [args];
  const sh = all[0] ?? {};
  const headers: string[] = Array.isArray(sh?.headers) ? sh.headers.map(String) : [];
  const rows: any[][] = Array.isArray(sh?.rows) ? sh.rows.slice(0, 60) : [];
  const cols = Math.max(headers.length, ...rows.map((r) => (Array.isArray(r) ? r.length : 0)), 1);
  const charts: any[] = Array.isArray(sh?.charts) ? sh.charts : [];
  const names: string[] = all.map((x, i) => String(x?.name ?? x?.sheet_name ?? `Sheet${i + 1}`));
  const hasHeader = headers.length > 0;
  return (
    <div className="lr-window">
      <div className="lr-window-bar"><span className="lr-dots" /><span className="lr-tab">{shortName(args?.relative_path ?? "sheet.xlsx")}</span></div>
      <div className="lr-sheet-wrap">
        <table className="lr-sheet">
          <thead>
            <tr><th className="lr-corner" />{Array.from({ length: cols }, (_, i) => <th key={i}>{colName(i)}</th>)}</tr>
          </thead>
          <tbody>
            {hasHeader && (
              <tr className="lr-row lr-header-row" style={{ animationDelay: "0ms" }}>
                <td className="lr-rownum">1</td>
                {Array.from({ length: cols }, (_, i) => <td key={i}>{headers[i] ?? ""}</td>)}
              </tr>
            )}
            {rows.map((r, ri) => (
              <tr className="lr-row" key={ri} style={{ animationDelay: `${Math.min(ri + 1, 40) * 70}ms` }}>
                <td className="lr-rownum">{ri + (hasHeader ? 2 : 1)}</td>
                {Array.from({ length: cols }, (_, i) => {
                  const c = cellText(Array.isArray(r) ? r[i] : undefined);
                  return <td key={i} className={c.cls}>{c.text}</td>;
                })}
              </tr>
            ))}
          </tbody>
        </table>
        {charts.length > 0 && (
          <div className="lr-sheet-charts">
            {charts.slice(0, 6).map((c, i) => (
              <span key={i} className="lr-chart-chip">📈 {String(c?.type ?? "column")} chart{c?.title ? `: ${String(c.title)}` : ""}</span>
            ))}
          </div>
        )}
      </div>
      <div className="lr-sheet-tabs">
        {names.map((n, i) => <div key={i} className={`lr-sheet-tab${i === 0 ? " on" : ""}`}>{n}</div>)}
      </div>
    </div>
  );
}

function XlsxOp({ o, i }: { o: any; i: number }) {
  const delay = { animationDelay: `${Math.min(i, 30) * 140}ms` };
  const on = o?.sheet ? `${o.sheet}!` : "";
  const cells = (m: any) => Object.entries(m ?? {}).slice(0, 8).map(([k, v]) => `${k} = ${cellText(v).text}`).join(", ") + (Object.keys(m ?? {}).length > 8 ? " …" : "");
  switch (o?.op) {
    case "set_cells":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">cells</span>{on}{o.cells ? cells(o.cells) : `${o.start ?? "?"}: ${Array.isArray(o.values) ? o.values.length : 0} row(s)`}</li>;
    case "format":
      return (
        <li className="lr-block lr-op" style={delay}>
          <span className="lr-op-tag fmt">format</span>{on}{String(o.range ?? "")}: {[fmtWords({ ...o, style: undefined, number_format: undefined }), o.fill ? `fill ${o.fill}` : "", o.number_format ? `format ${o.number_format}` : "", o.border ? `border ${o.border}` : ""].filter(Boolean).join(", ")}
          {o.fill && <span className="lr-swatch" style={{ background: runStyle({ color: o.fill }).color }} />}
        </li>
      );
    case "column_width":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">width</span>{on}column {String(o.columns ?? "")} → {String(o.width ?? "auto")}</li>;
    case "freeze":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">freeze</span>{on}{o.rows ?? 1} row(s), {o.cols ?? 0} column(s)</li>;
    case "append_rows":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag add">add rows</span>{on}{Array.isArray(o.rows) ? o.rows.slice(0, 3).map((r: any[]) => (r ?? []).map((v) => cellText(v).text).join(" | ")).join(" ; ") : ""}{Array.isArray(o.rows) && o.rows.length > 3 ? ` … (${o.rows.length} rows)` : ""}</li>;
    case "insert_rows":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag add">insert rows</span>{on}{o.count ?? 1} before row {o.before}</li>;
    case "delete_rows":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag del">delete rows</span>{on}{o.from}–{(o.from ?? 0) + (o.count ?? 1) - 1}</li>;
    case "merge":
    case "unmerge":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag fmt">{o.op}</span>{on}{String(o.range ?? "")}</li>;
    case "add_sheet":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag add">new sheet</span>“{String(o.name ?? "")}”</li>;
    case "rename_sheet":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">rename</span>“{String(o.sheet ?? "")}” → “{String(o.new_name ?? "")}”</li>;
    default:
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">{String(o?.op ?? "?")}</span>{JSON.stringify(o).slice(0, 120)}</li>;
  }
}

// ---------------- PowerPoint

const DECK_THEMES: Record<string, [string, string, string]> = {
  // background, text, accent (same colours as pptx_engine.rs)
  light: ["#FFFFFF", "#1F2937", "#2563EB"], violet: ["#15112B", "#E9E5FF", "#8B5CF6"], ocean: ["#0B2545", "#E6F1FF", "#13C4A3"],
  sunset: ["#FFF7ED", "#431407", "#EA580C"], forest: ["#F0FDF4", "#14532D", "#16A34A"],
};

function slideKind(s: any): string {
  if (typeof s?.layout === "string") return s.layout;
  if (s?.image) return "image";
  if (s?.table) return "table";
  if (s?.chart) return "chart";
  if (s?.left || s?.right) return "two_content";
  if (s?.bullets || s?.text) return "content";
  return "title";
}

// one slide drawn small, from the same spec the backend gets
function MiniSlide({ s, theme, i }: { s: any; theme: string; i: number }) {
  const [bg, fg, acc] = DECK_THEMES[theme] ?? DECK_THEMES.light;
  const kind = slideKind(s);
  const lines = (v: any) => (Array.isArray(v) ? v : typeof v === "string" ? v.split("\n") : []).slice(0, 5).map(itemText);
  const center = kind === "title" || kind === "title_slide" || kind === "cover";
  let body: React.ReactNode = null;
  if (kind === "two_content" || kind === "two_columns" || kind === "comparison") {
    body = <div className="lr-ms-cols">{[s.left, s.right].map((c, k) => <ul key={k}>{lines(c).map(([t, l], j) => <li key={j} style={{ marginLeft: l * 6 }}><InlineMd text={t} /></li>)}</ul>)}</div>;
  } else if (kind === "table") {
    const rows = [s.table?.headers ?? [], ...(s.table?.rows ?? [])].slice(0, 5);
    body = <table className="lr-ms-table"><tbody>{rows.map((r: any[], k: number) => <tr key={k} style={k === 0 ? { background: acc, color: "#fff" } : undefined}>{(r ?? []).slice(0, 4).map((c, j) => <td key={j}>{String(c ?? "")}</td>)}</tr>)}</tbody></table>;
  } else if (kind === "chart") {
    const vals: number[] = (s.chart?.values ?? []).map(Number).filter((x: number) => isFinite(x));
    const max = Math.max(1, ...vals);
    body = <div className="lr-ms-chart">{vals.slice(0, 8).map((v, k) => <div key={k} style={{ height: `${(v / max) * 100}%`, background: acc, opacity: 1 - k * 0.08 }} />)}</div>;
  } else if (kind === "image" || kind === "picture") {
    body = <div className="lr-ms-img" style={{ borderColor: acc }}>🖼 {shortName(String(s.image?.path ?? s.image ?? ""))}</div>;
  } else if (!center && kind !== "section" && kind !== "section_header") {
    body = <ul>{lines(s.bullets ?? s.text).map(([t, l], j) => <li key={j} style={{ marginLeft: l * 6 }}><InlineMd text={t} /></li>)}</ul>;
  }
  const sub = center || kind === "section" || kind === "section_header" ? String(s.subtitle ?? "") : "";
  return (
    <div className={`lr-ms${center ? " center" : ""}`} style={{ background: bg, color: fg, animationDelay: `${Math.min(i, 20) * 180}ms` }}>
      <div className="lr-ms-num">{i + 1}</div>
      <div className="lr-ms-title"><InlineMd text={String(s.title ?? "")} /></div>
      {!center && <div className="lr-ms-bar" style={{ background: acc }} />}
      {sub && <div className="lr-ms-sub" style={{ color: acc }}>{sub.split("\n")[0]}</div>}
      {body}
      {s.notes && <div className="lr-ms-notes" title={String(s.notes)}>🗒</div>}
    </div>
  );
}

function DeckStage({ args }: { args: any }) {
  const slides: any[] = Array.isArray(args?.slides) ? args.slides.slice(0, 24) : [];
  const theme = String(args?.theme ?? "light").toLowerCase();
  return (
    <div className="lr-read lr-deck">
      <div className="lr-read-title">📽️ {shortName(args?.relative_path ?? "deck.pptx")} <span className="lr-muted">— {slides.length} slide{slides.length === 1 ? "" : "s"}, {theme} theme</span></div>
      <div className="lr-deck-grid">{slides.map((s, i) => <MiniSlide key={i} s={s} theme={theme} i={i} />)}</div>
    </div>
  );
}

function PptxOp({ o, i }: { o: any; i: number }) {
  const delay = { animationDelay: `${Math.min(i, 30) * 140}ms` };
  const where = o?.slide ? `slide ${o.slide}${o.shape ? ` · ${o.shape}` : ""}: ` : "";
  const li = (tag: string, cls: string, body: React.ReactNode) => <li className="lr-block lr-op" style={delay}><span className={`lr-op-tag ${cls}`}>{tag}</span>{body}</li>;
  switch (o?.op) {
    case "replace_text": return li("replace", "", <>{where}“{String(o.find ?? "")}” → “{String(o.replace ?? "")}”</>);
    case "set_text": return li("text", "", <>{where}{(Array.isArray(o.bullets) ? o.bullets : [o.text]).slice(0, 4).map((x: any) => itemText(x)[0]).join(" · ")}</>);
    case "format_text": return li("format", "fmt", <>{where}{o.text ? `“${o.text}” ` : ""}{fmtWords(o)}{o.color && <span className="lr-swatch" style={{ background: runStyle({ color: o.color }).color }} />}</>);
    case "add_slide": return li("new slide", "add", <>{o.after ? `after ${o.after}: ` : ""}{slideKind(o)} “{String(o.title ?? "")}”</>);
    case "duplicate_slide": return li("duplicate", "add", <>slide {o.slide}</>);
    case "delete_slide": return li("delete", "del", <>slide {o.slide}</>);
    case "move_slide": return li("move", "", <>slide {o.slide} → position {o.to}</>);
    case "set_notes": return li("notes", "", <>{where}{String(o.text ?? "").slice(0, 100)}</>);
    case "add_image": return li("picture", "add", <>{where}{shortName(String(o.path ?? ""))} ({String(o.position ?? "center")})</>);
    default: return li(String(o?.op ?? "?"), "", JSON.stringify(o).slice(0, 120));
  }
}

function PptxEditStage({ card }: { card: Card }) {
  const ops: any[] = Array.isArray(card.args?.operations) ? card.args.operations.slice(0, 40) : [];
  let done: string[] = [];
  if (card.status === "ok") {
    const m = card.preview.match(/"changes":\s*(\[[^\]]*\])/);
    try { if (m) done = JSON.parse(m[1]); } catch { /* clipped preview */ }
  }
  return (
    <div className="lr-read lr-docedit">
      <div className="lr-read-title">🎞️ {shortName(card.args?.relative_path ?? "deck.pptx")} <span className="lr-muted">— theme, pictures and animations are kept</span></div>
      <ol className="lr-ops">{ops.map((o, i) => <PptxOp key={i} o={o} i={i} />)}</ol>
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "ok" && (
        <>
          <div className="lr-sub">Saved ✓ (a snapshot was taken first)</div>
          {done.length > 0 && <ul className="lr-doc-done">{done.map((d, i) => <li key={i}>✓ {d}</li>)}</ul>}
        </>
      )}
    </div>
  );
}

// edit_xlsx: planned changes, then what the backend confirms
function XlsxEditStage({ card }: { card: Card }) {
  const ops: any[] = Array.isArray(card.args?.operations) ? card.args.operations.slice(0, 40) : [];
  let done: string[] = [];
  if (card.status === "ok") {
    const m = card.preview.match(/"changes":\s*(\[[^\]]*\])/);
    try { if (m) done = JSON.parse(m[1]); } catch { /* clipped preview */ }
  }
  return (
    <div className="lr-read lr-docedit">
      <div className="lr-read-title">📊 {shortName(card.args?.relative_path ?? "book.xlsx")} <span className="lr-muted">— charts and formatting are kept</span></div>
      <ol className="lr-ops">{ops.map((o, i) => <XlsxOp key={i} o={o} i={i} />)}</ol>
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "ok" && (
        <>
          <div className="lr-sub">Saved ✓ (a snapshot was taken first)</div>
          {done.length > 0 && <ul className="lr-doc-done">{done.map((d, i) => <li key={i}>✓ {d}</li>)}</ul>}
        </>
      )}
    </div>
  );
}

// **bold**, *italic*, ~~strike~~ as the Word tools understand them
function InlineMd({ text }: { text: string }) {
  const parts = String(text ?? "").split(/(\*\*\*[^*]+\*\*\*|\*\*[^*]+\*\*|\*[^*\s][^*]*\*|~~[^~]+~~)/g);
  return (
    <>
      {parts.map((t, i) => {
        if (/^\*\*\*.+\*\*\*$/.test(t)) return <b key={i}><i>{t.slice(3, -3)}</i></b>;
        if (/^\*\*.+\*\*$/.test(t)) return <b key={i}>{t.slice(2, -2)}</b>;
        if (/^~~.+~~$/.test(t)) return <s key={i}>{t.slice(2, -2)}</s>;
        if (/^\*.+\*$/.test(t)) return <i key={i}>{t.slice(1, -1)}</i>;
        return <span key={i}>{t}</span>;
      })}
    </>
  );
}

function runStyle(r: any): React.CSSProperties {
  const c = typeof r?.color === "string" ? r.color : undefined;
  return {
    fontWeight: r?.bold ? 700 : undefined,
    fontStyle: r?.italic ? "italic" : undefined,
    textDecoration: [r?.underline ? "underline" : "", r?.strike ? "line-through" : ""].join(" ").trim() || undefined,
    color: c ? (/^#?[0-9a-f]{6}$/i.test(c) ? (c.startsWith("#") ? c : `#${c}`) : c) : undefined,
    fontSize: typeof r?.size === "number" ? `${Math.min(Math.max(r.size, 8), 28) * 1.2}px` : undefined,
    fontFamily: typeof r?.font === "string" ? r.font : undefined,
    textAlign: r?.align === "justify" ? "justify" : r?.align,
  };
}

function itemText(x: any): [string, number] {
  return x && typeof x === "object" ? [String(x.text ?? ""), Math.min(Number(x.level) || 0, 4)] : [String(x ?? ""), 0];
}

// the blocks of create_docx / edit_docx insert, drawn like a page
function DocBlocks({ blocks, delayStep = 160 }: { blocks: any[]; delayStep?: number }) {
  return (
    <>
      {blocks.slice(0, 80).map((b, i) => {
        const style = { animationDelay: `${Math.min(i, 40) * delayStep}ms`, ...runStyle(b) };
        const t = b?.type;
        if (t === "title") return <div key={i} className="lr-block lr-title" style={style}><InlineMd text={b.text} /></div>;
        if (t === "heading") {
          const lvl = Math.min(Math.max(Number(b.level) || 1, 1), 3);
          return <div key={i} className={`lr-block lr-h${lvl}`} style={style}><InlineMd text={b.text} /></div>;
        }
        if (t === "bullet_list" || t === "bullets" || t === "numbered_list") {
          const items: any[] = Array.isArray(b.items) ? b.items.slice(0, 40) : [];
          const Tag = t === "numbered_list" ? "ol" : "ul";
          return (
            <Tag key={i} className="lr-block lr-doc-list" style={style}>
              {items.map((x, j) => { const [tx, lvl] = itemText(x); return <li key={j} style={{ marginLeft: lvl * 22 }}><InlineMd text={tx} /></li>; })}
            </Tag>
          );
        }
        if (t === "table") {
          return (
            <table key={i} className="lr-block lr-doc-table" style={{ animationDelay: style.animationDelay }}>
              {Array.isArray(b.headers) && <thead><tr>{b.headers.map((h: any, j: number) => <th key={j}>{String(h)}</th>)}</tr></thead>}
              <tbody>{(b.rows ?? []).slice(0, 30).map((r: any[], j: number) => (
                <tr key={j}>{(r ?? []).map((c, k) => <td key={k}>{String(c)}</td>)}</tr>
              ))}</tbody>
            </table>
          );
        }
        if (t === "image") {
          return (
            <div key={i} className="lr-block lr-doc-img" style={{ animationDelay: style.animationDelay }}>
              <div className="lr-doc-img-box">🖼️ {shortName(String(b.path ?? "picture"))}</div>
              {b.caption && <div className="lr-doc-caption">{String(b.caption)}</div>}
            </div>
          );
        }
        if (t === "page_break") return <div key={i} className="lr-block lr-doc-break" style={{ animationDelay: style.animationDelay }}>page break</div>;
        if (Array.isArray(b?.runs)) {
          return <p key={i} className="lr-block lr-p" style={style}>{b.runs.map((r: any, k: number) => <span key={k} style={runStyle(r)}>{String(r?.text ?? "")}</span>)}</p>;
        }
        return <p key={i} className="lr-block lr-p" style={style}><InlineMd text={b?.text} /></p>;
      })}
    </>
  );
}

function footerText(a: any): string {
  const pn = a?.page_numbers;
  const pages = pn === true || pn === "page_of" ? "Page 1 of 1" : pn === "page" ? "Page 1" : pn === "number_only" ? "1" : "";
  const f = String(a?.footer ?? a?.text ?? "").replace("{page}", "1").replace("{pages}", "1");
  return [f, f.includes("1") && !pages ? "" : pages].filter(Boolean).join("    ");
}

function DocStage({ args }: { args: any }) {
  const blocks: any[] = Array.isArray(args?.blocks) ? args.blocks : [];
  const foot = footerText(args);
  return (
    <div className="lr-page-wrap">
      <div className="lr-page">
        {args?.header && <div className="lr-doc-hf">{String(args.header)}</div>}
        <DocBlocks blocks={blocks} />
        {foot && <div className="lr-doc-hf lr-doc-footer">{foot}</div>}
      </div>
    </div>
  );
}

function fmtWords(o: any): string {
  const w: string[] = [];
  for (const k of ["bold", "italic", "underline", "strike"]) if (typeof o?.[k] === "boolean") w.push(o[k] ? k : `not ${k}`);
  if (o?.color) w.push(`colour ${o.color}`);
  if (o?.size) w.push(`${o.size} pt`);
  if (o?.highlight) w.push(`highlight ${o.highlight}`);
  if (o?.font) w.push(o.font);
  if (o?.align) w.push(`align ${o.align}`);
  if (o?.style) w.push(`style ${o.style}`);
  return w.join(", ");
}

function where(o: any): string {
  if (o?.after != null) return `after block ${o.after}`;
  if (o?.before != null) return `before block ${o.before}`;
  return `at the ${o?.at ?? "end"}`;
}

function DocOp({ o, i }: { o: any; i: number }) {
  const q = (t: any) => `“${String(t ?? "")}”`;
  const delay = { animationDelay: `${Math.min(i, 30) * 140}ms` };
  switch (o?.op) {
    case "replace_text":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">replace</span><s className="lr-op-old">{String(o.find ?? "")}</s> → <span className="lr-op-new">{String(o.replace ?? "")}</span>{o.block != null && <span className="lr-muted"> (block {o.block})</span>}</li>;
    case "set_text":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">rewrite</span>block {o.block}: <span className="lr-op-new"><InlineMd text={o.text} /></span></li>;
    case "insert":
      return (
        <li className="lr-block lr-op" style={delay}>
          <span className="lr-op-tag add">insert</span>{where(o)}
          <div className="lr-op-page"><DocBlocks blocks={Array.isArray(o.blocks) ? o.blocks : []} delayStep={60} /></div>
        </li>
      );
    case "delete":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag del">delete</span>{o.to != null && o.to !== o.block ? `blocks ${o.block}–${o.to}` : `block ${o.block}`}</li>;
    case "delete_section":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag del">delete section</span>heading block {o.block} and everything under it</li>;
    case "format":
      return (
        <li className="lr-block lr-op" style={delay}>
          <span className="lr-op-tag fmt">format</span>
          {o.text ? q(o.text) : o.all ? "whole document" : o.to != null ? `blocks ${o.block}–${o.to}` : `block ${o.block}`}
          {o.text && o.block != null ? ` in block ${o.block}` : ""}: <span style={runStyle({ ...o, align: undefined, size: undefined })}>{fmtWords(o)}</span>
          {o.color && <span className="lr-swatch" style={{ background: runStyle(o).color }} />}
        </li>
      );
    case "table_set_cell":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">table</span>block {o.block}, row {o.row}, col {o.col} = <span className="lr-op-new">{q(o.text)}</span></li>;
    case "table_add_row":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag add">table</span>block {o.block}: new row {Array.isArray(o.cells) ? o.cells.map(String).join(" | ") : ""}</li>;
    case "table_delete_row":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag del">table</span>block {o.block}: delete row {o.row}</li>;
    case "set_header":
    case "set_footer":
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">{o.op === "set_header" ? "header" : "footer"}</span>{q(o.op === "set_footer" ? footerText(o) : o.text)}</li>;
    default:
      return <li className="lr-block lr-op" style={delay}><span className="lr-op-tag">{String(o?.op ?? "?")}</span>{JSON.stringify(o).slice(0, 120)}</li>;
  }
}

// edit_docx: the planned changes, then what the backend confirms it changed
function DocEditStage({ card }: { card: Card }) {
  const ops: any[] = Array.isArray(card.args?.operations) ? card.args.operations.slice(0, 40) : [];
  let done: string[] = [];
  if (card.status === "ok") {
    const m = card.preview.match(/"changes":\s*(\[[^\]]*\])/);
    try { if (m) done = JSON.parse(m[1]); } catch { /* clipped preview */ }
  }
  return (
    <div className="lr-read lr-docedit">
      <div className="lr-read-title">✏️ {shortName(card.args?.relative_path ?? "document.docx")} <span className="lr-muted">— formatting is kept</span></div>
      <ol className="lr-ops">{ops.map((o, i) => <DocOp key={i} o={o} i={i} />)}</ol>
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "ok" && (
        <>
          <div className="lr-sub">Saved ✓ (a snapshot was taken first)</div>
          {done.length > 0 && <ul className="lr-doc-done">{done.map((d, i) => <li key={i}>✓ {d}</li>)}</ul>}
        </>
      )}
    </div>
  );
}

function TerminalStage({ command, card }: { command: string; card: Card }) {
  const { shown, done } = useTypewriter(command);
  return (
    <div className="lr-window lr-terminal">
      <div className="lr-window-bar"><span className="lr-dots" /><span className="lr-tab">PowerShell</span></div>
      <pre className="lr-term-body">
        <span className="lr-prompt">PS&gt; </span>{shown}{!done && <span className="lr-caret" />}
        {"\n"}
        {done && card.status === "running" && <span className="lr-muted">running…</span>}
        {card.status !== "running" && card.status !== "waiting" && card.preview}
        {card.status === "waiting" && <span className="lr-amber">⏸ waiting for your approval</span>}
      </pre>
    </div>
  );
}

function BrowserStage({ url, card }: { url: string; card: Card }) {
  return (
    <div className="lr-window">
      <div className="lr-window-bar"><span className="lr-dots" /><span className="lr-url">🔒 {url}</span></div>
      {card.status === "running" && <div className="lr-loadbar" />}
      <pre className="lr-browser-body">
        {card.status === "running" ? "Loading…" : card.status === "waiting" ? "⏸ waiting for your approval" : card.preview}
      </pre>
    </div>
  );
}

// scheduled agent runs: the saved task with its rules, the list, a change
const REPEAT_WORDS: Record<string, string> = { none: "once", daily: "every day", weekdays: "every weekday", weekly: "every week" };
function ScheduleStage({ card }: { card: Card }) {
  let r: any = null;
  try { r = JSON.parse(card.preview); } catch { /* clipped */ }
  const a = card.args ?? {};
  const Task = ({ t }: { t: any }) => (
    <div className={`lr-sch-task lr-block${t.status === "paused" || t.status === "deleted" ? " lr-sch-off" : ""}`}>
      <div className="lr-sch-goal">{t.goal}</div>
      <div className="lr-sch-meta">
        <span className="lr-rem-rep">🔁 {REPEAT_WORDS[t.repeat] ?? t.repeat}</span>
        {t.next_run && <span>next run: <b>{t.next_run}</b></span>}
        {t.status !== "active" && <span>{t.status}</span>}
        {t.last_result && <span>last: {t.last_result.replace("_", " ")}</span>}
        <span className="lr-muted">#{t.id}</span>
      </div>
    </div>
  );
  return (
    <div className="lr-read lr-sch">
      {card.status === "waiting" && (
        <>
          <div className="lr-read-title">🗓️ New scheduled task — needs your approval</div>
          <div className="lr-sch-task"><div className="lr-sch-goal">{a.goal}</div>
            <div className="lr-sch-meta"><span className="lr-rem-rep">🔁 {REPEAT_WORDS[a.repeat ?? "none"] ?? a.repeat}</span><span>first: {a.when}</span></div></div>
          <div className="lr-amber lr-pdf-note">The agent will do this by itself at that time. While you're away, anything that needs approval is declined automatically.</div>
        </>
      )}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "declined" && <div className="lr-muted">You declined — nothing was scheduled.</div>}
      {card.status === "ok" && r && card.name === "schedule_task" && r.task && (
        <>
          <div className="lr-read-title">🗓️ Scheduled</div>
          <Task t={r.task} />
          <div className="lr-muted lr-rem-note">{r.rules}</div>
        </>
      )}
      {card.status === "ok" && r && card.name === "list_scheduled_tasks" && (
        <>
          <div className="lr-read-title">🗓️ Scheduled tasks <span className="lr-muted">— now {r.now}</span></div>
          {(r.tasks ?? []).length === 0 && <div className="lr-muted">Nothing scheduled.</div>}
          {(r.tasks ?? []).map((t: any) => <Task key={t.id} t={t} />)}
        </>
      )}
      {card.status === "ok" && r && card.name === "update_scheduled_task" && <><div className="lr-read-title">🗓️ Updated</div><Task t={r} /></>}
    </div>
  );
}

// reminders: a notification preview (set), the upcoming list, a cancelled item
function ReminderStage({ card }: { card: Card }) {
  let r: any = null;
  try { r = JSON.parse(card.preview); } catch { /* clipped */ }
  const rep = (x?: string) => (x && x !== "none" ? <span className="lr-rem-rep">🔁 {x}</span> : null);
  const Item = ({ v, struck }: { v: any; struck?: boolean }) => (
    <div className={`lr-rem-item lr-block${struck ? " lr-rem-struck" : ""}`}>
      <div className="lr-rem-when">{v.due}</div>
      <div className="lr-rem-text">{v.text}</div>
      {rep(v.repeat)}<span className="lr-muted lr-rem-id">#{v.id}</span>
    </div>
  );
  return (
    <div className="lr-read lr-rem">
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "running" && <div className="lr-muted">Working…</div>}
      {card.status === "ok" && r && card.name === "set_reminder" && r.reminder && (
        <>
          <div className="lr-rem-toast lr-block">
            <div className="lr-rem-app">⏰ Reminder · AI CoWorker</div>
            <div className="lr-rem-big">{r.reminder.text}</div>
            <div className="lr-rem-meta">{r.reminder.due} · {r.in_words} {rep(r.reminder.repeat)}</div>
          </div>
          <div className="lr-muted lr-rem-note">This is how the notification will look. It pops up while AI CoWorker is running.</div>
        </>
      )}
      {card.status === "ok" && r && card.name === "list_reminders" && (
        <>
          <div className="lr-read-title">⏰ Coming up <span className="lr-muted">— now {r.now}</span></div>
          {(r.upcoming ?? []).length === 0 && <div className="lr-muted">No reminders waiting.</div>}
          {(r.upcoming ?? []).map((v: any) => <Item key={v.id} v={v} />)}
          {(r.recent ?? []).length > 0 && <div className="lr-muted lr-rem-sub">Recently</div>}
          {(r.recent ?? []).map((v: any) => <Item key={v.id} v={v} struck={v.status === "cancelled"} />)}
        </>
      )}
      {card.status === "ok" && r && card.name === "cancel_reminder" && (
        <><div className="lr-read-title">🔕 Cancelled</div><Item v={r} struck /></>
      )}
    </div>
  );
}

// web_search: a search box and the result list (titles, sites, snippets)
function searchHits(preview: string): { hits: { title: string; url: string; snippet: string; published?: string }[]; provider: string } {
  try {
    const r = JSON.parse(preview);
    return { hits: Array.isArray(r.results) ? r.results : [], provider: String(r.provider ?? "") };
  } catch {
    // the Live preview is clipped at 4,000 characters: recover the complete hits
    const str = (s: string | undefined) => { try { return s === undefined ? "" : JSON.parse(`"${s}"`); } catch { return s ?? ""; } };
    const re = /"title":"((?:[^"\\]|\\.)*)","url":"((?:[^"\\]|\\.)*)"(?:,"snippet":"((?:[^"\\]|\\.)*)")?/g;
    return { hits: [...preview.matchAll(re)].map((m) => ({ title: str(m[1]), url: str(m[2]), snippet: str(m[3]) })), provider: (preview.match(/"provider":"([^"]*)"/) || [])[1] ?? "" };
  }
}

function SearchStage({ card }: { card: Card }) {
  const a = card.args ?? {};
  const { hits, provider } = card.status === "ok" ? searchHits(card.preview) : { hits: [], provider: "" };
  const site = (u: string) => { try { return new URL(u).hostname.replace(/^www\./, ""); } catch { return u; } };
  const chips = [a.topic === "news" ? "news" : "", a.time_range ? `past ${a.time_range}` : "", ...(Array.isArray(a.include_domains) ? a.include_domains.map((d: string) => `only ${d}`) : []), ...(Array.isArray(a.exclude_domains) ? a.exclude_domains.map((d: string) => `not ${d}`) : [])].filter(Boolean);
  return (
    <div className="lr-read lr-search">
      <div className="lr-search-box"><span>🔎</span><span className="lr-search-q">{String(a.query ?? "")}</span>{card.status === "running" && <span className="lr-search-spin" />}</div>
      {chips.length > 0 && <div className="lr-search-chips">{chips.map((c) => <span key={c} className="lr-chip">{c}</span>)}</div>}
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval — the search words will be sent to the search service</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "declined" && <div className="lr-muted">You declined — nothing was searched.</div>}
      {card.status === "ok" && (
        <>
          <div className="lr-search-meta">{hits.length} result{hits.length === 1 ? "" : "s"}{provider ? ` · ${provider}` : ""} · text from websites, treated as untrusted</div>
          <ol className="lr-search-list">
            {hits.map((h, i) => (
              <li key={h.url + i} className="lr-block" style={{ animationDelay: `${Math.min(i, 10) * 70}ms` }}>
                <div className="lr-search-site">{site(h.url)}{h.published ? ` · ${h.published}` : ""}</div>
                <div className="lr-search-title">{h.title}</div>
                {h.snippet && <div className="lr-search-snip">{h.snippet}</div>}
              </li>
            ))}
          </ol>
          {hits.length === 0 && <div className="lr-muted">No results.</div>}
        </>
      )}
    </div>
  );
}

function ReadStage({ card }: { card: Card }) {
  return (
    <div className={`lr-read ${card.status === "running" ? "lr-scanning" : ""}`}>
      <div className="lr-read-title">{icon(card.name)} {describe(card.name, card.args)}</div>
      <pre className="lr-read-body">{card.status === "running" ? "…" : card.preview || "(empty)"}</pre>
    </div>
  );
}

function GenericStage({ card }: { card: Card }) {
  return (
    <div className="lr-read">
      <div className="lr-read-title">{icon(card.name)} {describe(card.name, card.args)}</div>
      <div className="lr-sub">Arguments</div>
      <pre className="lr-read-body">{JSON.stringify(card.args, null, 2)}</pre>
      {card.status !== "running" && (
        <>
          <div className="lr-sub">Result</div>
          <pre className="lr-read-body">{card.preview}</pre>
        </>
      )}
    </div>
  );
}
// the agent's to-do list (update_checklist): pinned on top of the steps, and on the stage
function Checklist({ items, pinned }: { items: any; pinned?: boolean }) {
  const list: { text: string; done: boolean; skipped?: string }[] = Array.isArray(items) ? items.filter((x: any) => x && typeof x.text === "string") : [];
  const skip = (x: { done: boolean; skipped?: string }) => !x.done && typeof x.skipped === "string" && x.skipped.trim() !== "";
  const done = list.filter((x) => x.done || skip(x)).length;
  return (
    <div className={`lr-checklist ${pinned ? "lr-checklist-pinned" : ""}`}>
      <div className="lr-checklist-head">
        <span>📋 Plan</span>
        <span className={done === list.length ? "lr-checklist-all" : "lr-muted"}>{done}/{list.length}</span>
      </div>
      <div className="lr-checklist-bar"><div style={{ width: `${list.length ? (done / list.length) * 100 : 0}%` }} /></div>
      <ul>
        {list.map((x, i) => (
          <li key={i} className={x.done ? "done" : skip(x) ? "skipped" : ""}>
            <span className="lr-check">{x.done ? "✓" : skip(x) ? "⊘" : ""}</span>
            <span>{x.text}{skip(x) && <span className="lr-skip-why"> — not done: {x.skipped}</span>}</span>
          </li>
        ))}
      </ul>
    </div>
  );
}

// ---------------- data analysis (analyze_data / make_chart)

function queryChips(a: any): string[] {
  const chips: string[] = [];
  const list = (v: any) => (Array.isArray(v) ? v : v ? [v] : []);
  for (const f of list(a.filters ?? a.filter)) chips.push(`where ${f.column} ${f.op ?? "="} ${f.value === undefined ? "" : JSON.stringify(f.value)}`.trim());
  if (a.group_by) chips.push(`per ${list(a.group_by).join(", ")}`);
  for (const g of list(a.aggregate)) chips.push(`${g.fn ?? g.function ?? "sum"}${g.column ? ` of ${g.column}` : ""}`);
  if (a.pivot) chips.push(`pivot ${a.pivot.rows} × ${a.pivot.columns}${a.pivot.value ? ` (${a.pivot.fn ?? "sum"} of ${a.pivot.value})` : ""}`);
  if (Array.isArray(a.columns)) chips.push(`columns ${a.columns.join(", ")}`);
  if (a.sort) chips.push(`sort by ${typeof a.sort === "string" ? a.sort : a.sort.by}${a.sort?.desc ? " ↓" : ""}`);
  if (a.limit) chips.push(`top ${a.limit}`);
  if (a.describe) chips.push("profile every column");
  return chips;
}

function DataStage({ card, root }: { card: Card; root: string }) {
  const a = card.args ?? {};
  let res: any = null;
  try { res = JSON.parse(card.preview); } catch { /* clipped preview */ }
  const table = res?.result ?? res?.data;
  const cols: any[] | undefined = res?.columns;
  const cell = (v: any) => (v === null || v === undefined ? "" : typeof v === "number" ? v.toLocaleString() : String(v));
  return (
    <div className="lr-read lr-data">
      <div className="lr-read-title">{card.name === "make_chart" ? "📈" : "🧮"} {shortName(a.relative_path ?? "")}{a.sheet ? ` · ${a.sheet}` : ""} <span className="lr-muted">— no code is run</span></div>
      <div className="lr-data-chips">{queryChips(a).map((c, i) => <span key={i} className="lr-chip">{c}</span>)}{card.name === "make_chart" && <span className="lr-chip">{a.chart_type ?? "bar"} chart</span>}</div>
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "ok" && card.name === "make_chart" && res?.saved_to && (
        <div className="lr-chart"><Thumb root={root} path={res.saved_to} size={640} /><div className="lr-muted">saved {res.saved_to}</div></div>
      )}
      {card.status === "ok" && table?.headers?.length > 0 && card.name === "analyze_data" && (
        <div className="lr-sheet-wrap">
          <table className="lr-sheet">
            <thead><tr>{table.headers.map((h: string, i: number) => <th key={i}>{h}</th>)}</tr></thead>
            <tbody>{(table.rows ?? []).slice(0, 30).map((r: any[], i: number) => <tr key={i} className="lr-block" style={{ animationDelay: `${Math.min(i, 20) * 60}ms` }}>{r.map((v, j) => <td key={j} className={typeof v === "number" ? "num" : ""}>{cell(v)}</td>)}</tr>)}</tbody>
          </table>
          {res.rows_matched !== undefined && <div className="lr-muted">{res.rows_matched} of {res.rows_in_file} rows matched{res.result_rows > 30 ? ` · ${res.result_rows} result rows` : ""}</div>}
        </div>
      )}
      {card.status === "ok" && cols && (
        <div className="lr-sheet-wrap">
          <table className="lr-sheet">
            <thead><tr><th>column</th><th>type</th><th>filled</th><th>min</th><th>max</th><th>mean</th></tr></thead>
            <tbody>{cols.slice(0, 40).map((c: any, i: number) => <tr key={i}><td>{c.column}</td><td>{c.type}</td><td className="num">{c.filled}</td><td className="num">{cell(c.min ?? c.earliest)}</td><td className="num">{cell(c.max ?? c.latest)}</td><td className="num">{cell(c.mean)}</td></tr>)}</tbody>
          </table>
        </div>
      )}
      {card.status === "ok" && !res && <div className="lr-muted">Result received.</div>}
    </div>
  );
}

// ---------------- file cleanup (find_duplicates / folder_sizes / bulk_rename / organize_files)

function CleanupStage({ card }: { card: Card }) {
  const a = card.args ?? {};
  let r: any = null;
  try { r = JSON.parse(card.preview); } catch { /* clipped preview */ }
  const title: Record<string, string> = { find_duplicates: "👯 Duplicate files", folder_sizes: "💽 What takes space", bulk_rename: "🏷️ Rename", organize_files: "🗂️ Sort into folders" };
  const preview = !!a.dry_run;
  const delay = (i: number) => ({ animationDelay: `${Math.min(i, 25) * 70}ms` });
  return (
    <div className="lr-read lr-clean">
      <div className="lr-read-title">
        {title[card.name] ?? card.name} <span className="lr-muted">— {a.relative_path || "."}{preview ? " · preview, nothing changed yet" : ""}</span>
      </div>
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "ok" && !r && <div className="lr-muted">Done.</div>}

      {card.status === "ok" && r && card.name === "find_duplicates" && (
        <>
          <div className="lr-clean-sum">{r.duplicate_groups === 0 ? `No duplicates among ${r.files_checked} files.` : `${r.extra_copies} extra cop${r.extra_copies === 1 ? "y" : "ies"} in ${r.duplicate_groups} group${r.duplicate_groups === 1 ? "" : "s"} · ${r.wasted} wasted · ${r.files_checked} files checked`}</div>
          {(r.groups ?? []).slice(0, 8).map((g: any, i: number) => (
            <div key={i} className="lr-dup lr-block" style={delay(i)}>
              <div className="lr-dup-head">{g.copies} copies · {g.size} each</div>
              <div className="lr-dup-file keep"><span className="lr-op-tag add">keep</span>{g.keep}</div>
              {(g.extras ?? []).slice(0, 5).map((x: string, j: number) => <div key={j} className="lr-dup-file"><span className="lr-op-tag del">extra</span>{x}</div>)}
            </div>
          ))}
        </>
      )}

      {card.status === "ok" && r && card.name === "folder_sizes" && (
        <>
          <div className="lr-clean-sum">{r.total} in {r.files} files</div>
          <div className="lr-bars">
            {(r.by_type ?? []).map((t: any, i: number) => (
              <div key={t.type} className="lr-bar-row lr-block" style={delay(i)}>
                <span className="lr-bar-label">{t.type}</span>
                <span className="lr-bar"><span style={{ width: `${Math.max(t.percent, 1)}%` }} /></span>
                <span className="lr-bar-val">{t.size} · {t.percent}%</span>
              </div>
            ))}
          </div>
          <div className="lr-h">Largest files</div>
          {(r.largest_files ?? []).slice(0, 8).map((f: any, i: number) => (
            <div key={f.path} className="lr-dup-file lr-block" style={delay(i)}><span className="lr-size">{f.size}</span>{f.path}<span className="lr-muted"> · {f.modified}</span></div>
          ))}
        </>
      )}

      {card.status === "ok" && r && card.name === "bulk_rename" && (
        <>
          <div className="lr-clean-sum">{preview ? `${r.would_rename} file(s) would be renamed` : `${r.renamed} file(s) renamed`}{r.unchanged ? ` · ${r.unchanged} already right` : ""}</div>
          <div className="lr-rns">
            {(r.changes ?? []).slice(0, 30).map((c: any, i: number) => (
              <div key={i} className="lr-rn lr-block" style={delay(i)}><span className="lr-old">{c.from}</span><span className="lr-rn-arrow">→</span><span className="lr-new">{c.to}</span></div>
            ))}
          </div>
        </>
      )}

      {card.status === "ok" && r && card.name === "organize_files" && (
        <>
          <div className="lr-clean-sum">{preview ? `${r.would_move} file(s) would move` : `${r.moved} file(s) moved`} into {(r.into ?? []).length} folder(s)</div>
          <div className="lr-buckets">
            {(r.into ?? []).map((b: any, i: number) => (
              <div key={b.folder} className="lr-bucket lr-block" style={delay(i)}>
                <div className="lr-bucket-name">📁 {b.folder} <span className="lr-muted">{b.files}</span></div>
                {(b.examples ?? []).map((e: string) => <div key={e} className="lr-bucket-file">{e}</div>)}
              </div>
            ))}
          </div>
        </>
      )}
    </div>
  );
}

// ---------------- PDF tools (create / stamp / rotate / split / compress)

function PdfPage({ label, mark, numberAt, turn = 0, delay = 0 }: { label?: string; mark?: string; numberAt?: string; turn?: number; delay?: number }) {
  const pos = (numberAt ?? "bottom-center").split("-");
  return (
    <div className="lr-pdf-slot lr-block" style={{ animationDelay: `${delay}ms` }}>
      <div className="lr-pdf-page" style={{ transform: `rotate(${turn}deg)` }}>
        <div className="lr-pdf-lines"><i /><i /><i /><i /><i /></div>
        {mark && <div className="lr-pdf-mark">{mark}</div>}
        {label && <div className={`lr-pdf-num ${pos[0]} ${pos[1] ?? "center"}`}>{label}</div>}
      </div>
    </div>
  );
}

function PdfStage({ card }: { card: Card }) {
  const a = card.args ?? {};
  let r: any = null;
  try { r = JSON.parse(card.preview); } catch { /* clipped preview */ }
  const title: Record<string, string> = { create_pdf: "📄 New PDF", stamp_pdf: "🔖 Page numbers & watermark", rotate_pdf_pages: "↻ Rotate pages", split_pdf: "✂️ Split PDF", compress_pdf: "🗜️ Smaller PDF" };
  const src = card.name === "create_pdf" ? (a.source_relative_path || "your notes") : (a.relative_path || "");
  const delay = (i: number) => Math.min(i, 12) * 80;
  const outline: string[] = card.name === "create_pdf" && typeof a.content === "string"
    ? a.content.split("\n").filter((l: string) => /^#{1,3} /.test(l.trim())).slice(0, 10).map((l: string) => l.trim())
    : [];
  return (
    <div className="lr-read lr-pdf">
      <div className="lr-read-title">{title[card.name] ?? card.name} <span className="lr-muted">— {src} → {card.name === "split_pdf" ? `${a.output_folder || "."}/` : (a.output_relative_path ?? "")} · original not changed</span></div>
      {card.status === "waiting" && <div className="lr-amber">⏸ waiting for your approval</div>}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {card.status === "declined" && <div className="lr-muted">You declined — nothing was written.</div>}

      {card.name === "create_pdf" && outline.length > 0 && (
        <div className="lr-pdf-outline">{outline.map((h, i) => <div key={i} className={`lr-block h${h.indexOf(" ")}`} style={{ animationDelay: `${delay(i)}ms` }}>{h.replace(/^#+ /, "")}</div>)}</div>
      )}
      {card.status === "ok" && r && card.name === "create_pdf" && (
        <div className="lr-clean-sum">{r.pages} page{r.pages === 1 ? "" : "s"}{r.tables ? ` · ${r.tables} table${r.tables === 1 ? "" : "s"}` : ""}{r.list_items ? ` · ${r.list_items} list items` : ""}</div>
      )}

      {card.name === "stamp_pdf" && (
        <>
          <div className="lr-pdf-row">{[0, 1, 2].map((i) => (
            <PdfPage key={i} delay={delay(i)} mark={a.watermark} numberAt={a.position}
              label={a.page_numbers ? String(a.number_format || "Page {n} of {total}").replace("{n}", String((a.start_at ?? 1) + i)).replace("{total}", r?.total_pages ? String(r.total_pages) : "N") : undefined} />
          ))}</div>
          {card.status === "ok" && r && <div className="lr-clean-sum">{r.pages_stamped} of {r.total_pages} pages stamped{r.first_number ? ` · “${r.first_number}” … “${r.last_number}”` : ""}{r.watermark ? ` · watermark “${r.watermark}”` : ""}</div>}
        </>
      )}

      {card.name === "rotate_pdf_pages" && (
        <>
          <div className="lr-pdf-row">{(Array.isArray(r?.pages_rotated) ? r.pages_rotated.slice(0, 4) : [null, null, null]).map((n: number | null, i: number) => (
            <div key={i} className="lr-pdf-col"><PdfPage delay={delay(i)} turn={card.status === "ok" ? Number(r?.degrees ?? a.degrees ?? 90) : 0} />{n !== null && <span className="lr-muted">page {n}</span>}</div>
          ))}</div>
          {card.status === "ok" && r && <div className="lr-clean-sum">Turned {r.pages_rotated?.length ?? 0} of {r.total_pages} pages by {r.degrees}° clockwise</div>}
        </>
      )}

      {card.status === "ok" && r && card.name === "split_pdf" && (
        <>
          <div className="lr-clean-sum">{r.files?.length ?? 0} files from {r.total_pages} pages</div>
          <div className="lr-buckets">{(r.files ?? []).slice(0, 24).map((f: any, i: number) => (
            <div key={f.file} className="lr-bucket lr-block" style={{ animationDelay: `${delay(i)}ms` }}>
              <div className="lr-bucket-name">📄 {shortName(f.file)}</div>
              <div className="lr-bucket-file">pages {f.pages} · {f.page_count} page{f.page_count === 1 ? "" : "s"}</div>
            </div>
          ))}</div>
        </>
      )}

      {card.status === "ok" && r && card.name === "compress_pdf" && (
        <>
          <div className="lr-bars">
            <div className="lr-bar-row"><span className="lr-bar-label">before</span><span className="lr-bar"><span style={{ width: "100%" }} /></span><span className="lr-bar-val">{r.original_size}</span></div>
            <div className="lr-bar-row lr-block"><span className="lr-bar-label">after</span><span className="lr-bar"><span style={{ width: `${Math.max(2, 100 - (r.saved_percent ?? 0))}%` }} /></span><span className="lr-bar-val">{r.new_size}{r.output ? ` · −${r.saved_percent}%` : ""}</span></div>
          </div>
          <div className="lr-clean-sum">{r.output ? `${r.images_recompressed} photo(s) re-saved` : "No smaller file was possible — nothing written."}</div>
        </>
      )}

      {card.status === "ok" && r?.note && <div className="lr-amber lr-pdf-note">{String(r.note).replace(/\s*Tell the user\.?$/, "")}</div>}
      {card.status === "ok" && !r && <div className="lr-muted">Done.</div>}
    </div>
  );
}

function Stage({ card, root }: { card: Card; root: string }) {
  const a = card.args ?? {};
  switch (card.name) {
    case "update_checklist": return <Checklist items={a.items} />;
    case "write_file": return <EditorStage key={card.id} path={a.relative_path ?? ""} content={String(a.content ?? "")} />;
    case "edit_file": return <DiffStage key={card.id} path={a.relative_path ?? ""} oldText={String(a.old_text ?? "")} newText={String(a.new_text ?? "")} />;
    case "create_xlsx": return <SheetStage key={card.id} args={a} />;
    case "edit_xlsx": return <XlsxEditStage key={card.id} card={card} />;
    case "analyze_data":
    case "make_chart": return <DataStage key={card.id} card={card} root={root} />;
    case "find_duplicates":
    case "folder_sizes":
    case "bulk_rename":
    case "organize_files": return <CleanupStage key={card.id} card={card} />;
    case "create_pdf":
    case "stamp_pdf":
    case "rotate_pdf_pages":
    case "split_pdf":
    case "compress_pdf": return <PdfStage key={card.id} card={card} />;
    case "create_pptx": return <DeckStage key={card.id} args={a} />;
    case "edit_pptx": return <PptxEditStage key={card.id} card={card} />;
    case "create_docx": return <DocStage key={card.id} args={a} />;
    case "edit_docx": return <DocEditStage key={card.id} card={card} />;
    case "execute_command": return <TerminalStage key={card.id} command={String(a.command ?? "")} card={card} />;
    case "fetch_url": return <BrowserStage url={String(a.url ?? "")} card={card} />;
    case "web_search": return <SearchStage key={card.id} card={card} />;
    case "set_reminder":
    case "list_reminders":
    case "cancel_reminder": return <ReminderStage key={card.id} card={card} />;
    case "schedule_task":
    case "list_scheduled_tasks":
    case "update_scheduled_task": return <ScheduleStage key={card.id} card={card} />;
    case "delete_file":
      return (
        <div className={`lr-delete ${card.status === "ok" ? "lr-shred" : ""}`}>
          <div className="lr-big-icon">{a.recursive ? "📁" : "📄"}</div>
          <div>{norm(a.relative_path)}</div>
          <div className="lr-muted">{card.status === "waiting" ? "waiting for your approval" : card.status === "ok" ? "deleted (a snapshot was taken first)" : card.status === "declined" ? "you declined — nothing deleted" : ""}</div>
        </div>
      );
    case "move_rename":
      return (
        <div className="lr-move">
          <span className="lr-chip">{norm(a.from_relative_path)}</span>
          <span className="lr-arrow">⟶</span>
          <span className="lr-chip">{norm(a.to_relative_path)}</span>
        </div>
      );
    case "create_directory":
      return <div className="lr-delete lr-pop"><div className="lr-big-icon">📁</div><div>{norm(a.relative_path)}</div></div>;
    default:
      if (DESKTOP_TOOLS.includes(card.name)) return <DesktopStage card={card} />;
      if (IMAGE_TOOLS.includes(card.name)) return <ImageStage card={card} workspaceRoot={root} />;
      if (VIDEO_TOOLS.includes(card.name)) return <VideoStage key={card.id} card={card} workspaceRoot={root} />;
      if (emailTool(card.name)) return <EmailStage card={card} />;
      if (calTool(card.name)) return <CalendarStage card={card} />;
               if (notesTool(card.name)) return <NotesStage card={card} />;
               if (["read_file", "read_docx", "read_spreadsheet", "list_directory", "search_files", "get_file_metadata", "git_diff", "git_status", "git_log"].includes(card.name))
        return <ReadStage card={card} />;
      return <GenericStage card={card} />;
  }
}

// ---------- file tree ----------
interface TreeNode { name: string; path: string; isDir: boolean; mark: FileMark; children: TreeNode[] }

function buildTree(current: Map<string, FileInfo>, marks: Map<string, FileMark>, ghosts: Map<string, FileInfo>): TreeNode[] {
  const root: TreeNode = { name: "", path: "", isDir: true, mark: undefined, children: [] };
  const all = new Map<string, FileInfo>([...ghosts, ...current]);
  const paths = [...all.keys()].sort();
  const find = (parent: TreeNode, name: string, path: string, isDir: boolean) => {
    let n = parent.children.find((c) => c.name === name);
    if (!n) { n = { name, path, isDir, mark: marks.get(path), children: [] }; parent.children.push(n); }
    return n;
  };
  for (const p of paths) {
    const parts = p.split("/");
    let node = root;
    parts.forEach((part, i) => {
      const sub = parts.slice(0, i + 1).join("/");
      const isLast = i === parts.length - 1;
      node = find(node, part, sub, isLast ? all.get(p)!.isDir : true);
    });
  }
  const sort = (n: TreeNode) => {
    n.children.sort((a, b) => (a.isDir === b.isDir ? a.name.localeCompare(b.name) : a.isDir ? -1 : 1));
    n.children.forEach(sort);
  };
  sort(root);
  return root.children;
}

function Tree({ nodes, active, depth = 0 }: { nodes: TreeNode[]; active: Set<string>; depth?: number }) {
  return (
    <>
      {nodes.map((n) => (
        <div key={n.path}>
          <div
            key={`${n.path}:${n.mark ?? ""}`}
            className={`lr-node ${n.mark ? `lr-mark-${n.mark}` : ""} ${active.has(n.path) ? "lr-active" : ""}`}
            style={{ paddingLeft: 10 + depth * 14 }}
          >
            <span className="lr-node-icon">{n.isDir ? "📁" : "📄"}</span>
            <span className="lr-node-name">{n.name}</span>
            {n.mark && <span className={`lr-badge lr-badge-${n.mark}`}>{n.mark}</span>}
          </div>
          {n.children.length > 0 && <Tree nodes={n.children} active={active} depth={depth + 1} />}
        </div>
      ))}
    </>
  );
}

// ---------- recordings (replay) ----------
type TreeEvent = { kind: "tree"; baseline: boolean; files: [string, boolean, number | null, number | null][] };
type DecisionEvent = { kind: "decision"; approved: boolean };
type RecEvent = AgentEvent | TreeEvent | DecisionEvent;
interface Recording { version: number; goal: string; workspace: string; started_at: number; events: { t: number; e: RecEvent }[] }
interface RecordingInfo { file: string; goal: string; workspace: string; started_at: number; duration_ms: number; actions: number; outcome: string }

const MAX_REPLAY_GAP_MS = 1800; // long API waits are skipped during replay
const SPEEDS = [1, 2, 4];

const treeToEvent = (m: Map<string, FileInfo>, baseline: boolean): TreeEvent => ({
  kind: "tree",
  baseline,
  files: [...m.entries()].map(([p, f]) => [p, f.isDir, f.size ?? null, f.mtime ?? null]),
});
const eventToTree = (e: TreeEvent) =>
  new Map<string, FileInfo>(e.files.map(([p, isDir, size, mtime]) => [p, { isDir, size: size ?? undefined, mtime: mtime ?? undefined }]));

function fmtDate(ms: number) {
  try { return new Date(ms).toLocaleString(); } catch { return String(ms); }
}

function ReplayList({ onPick, onClose }: { onPick: (file: string) => void; onClose: () => void }) {
  const [items, setItems] = useState<RecordingInfo[] | null>(null);
  const [err, setErr] = useState("");
  useEffect(() => {
    invoke<RecordingInfo[]>("list_recordings_tool").then(setItems).catch((e) => setErr(String(e)));
  }, []);
  return (
    <div className="lr-overlay" onClick={onClose}>
      <div className="lr-shell lr-list-shell" onClick={(ev) => ev.stopPropagation()}>
        <header className="lr-header">
          <div className="lr-head-text">
            <div className="lr-goal">▶ Replays</div>
            <div className="lr-phase">Every run is recorded. Replay one like a video — no AI calls, works offline.</div>
          </div>
          <button className="lr-close" onClick={onClose}>✕</button>
        </header>
        <div className="lr-list">
          {err && <div className="lr-card-err">{err}</div>}
          {items === null && !err && <div className="lr-muted">Loading…</div>}
          {items && items.length === 0 && <div className="lr-muted">No recordings yet. Run the agent once and it will appear here.</div>}
          {items?.map((r) => (
            <button key={r.file} className="lr-rec" onClick={() => onPick(r.file)}>
              <span className={`lr-rec-dot lr-rec-${r.outcome}`} />
              <span className="lr-rec-main">
                <span className="lr-rec-goal">{r.goal || "(no goal)"}</span>
                <span className="lr-muted">{fmtDate(r.started_at)} · {r.actions} action{r.actions === 1 ? "" : "s"} · {(r.duration_ms / 1000).toFixed(1)}s · {r.outcome}</span>
              </span>
              <span className="lr-rec-play">▶</span>
            </button>
          ))}
        </div>
      </div>
    </div>
  );
}

// ---------- run report (📄 Export report): one self-contained HTML page ----------
interface ReportData {
  goal: string; startedAt: number; seconds: number; outcome: "done" | "stopped"; answer: string;
  cards: Card[]; plan: any; files: [string, FileMark][]; decisions: Record<string, boolean>; modelNote: string | null; replay: boolean;
}

const esc = (v: unknown) =>
  String(v ?? "").replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c] as string));

function buildReport(d: ReportData): string {
  const plan: { text: string; done: boolean }[] = Array.isArray(d.plan) ? d.plan.filter((x: any) => x && typeof x.text === "string") : [];
  const checks = d.cards.filter((c) => c.name === "claim_check" || c.name === "checklist_check" || c.name === "plan_check");
  const tiers = { safe: 0, mutating: 0, privileged: 0 } as Record<string, number>;
  d.cards.forEach((c) => { if (c.tier in tiers) tiers[c.tier]++; });
  const approvals = Object.values(d.decisions);
  const stepRows = d.cards.map((c, i) => {
    const decided = d.decisions[c.id];
    const result = checks.includes(c) ? (c.status === "ok" ? "✓ passed" : "! caught") : c.status === "ok" ? "✓ ok" : c.status === "declined" ? "⊘ declined" : c.status === "waiting" ? "⏸ waiting" : c.status === "running" ? "…" : "✕ error";
    return `<tr class="${c.status}"><td>${i + 1}</td><td>${esc(describe(c.name, c.args))}<div class="tool">${esc(c.name)}</div>${c.status === "error" || checks.includes(c) ? `<div class="note">${esc(c.preview.slice(0, 300))}</div>` : ""
      }</td><td><span class="tier ${esc(c.tier)}">${esc(TIER_LABEL[c.tier] ?? c.tier)}</span>${decided === undefined ? "" : `<div class="note">${decided ? "you approved" : "you declined"}</div>`
      }</td><td>${result}</td><td>${c.durationMs !== undefined ? esc(fmtMs(c.durationMs)) : ""}</td></tr>`;
  }).join("");
  const fileRows = d.files.map(([p, m]) => `<li><span class="mark ${esc(m)}">${esc(m)}</span> ${esc(p)}</li>`).join("");
  return `<!DOCTYPE html>
<html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>AI CoWorker run report</title>
<style>
  :root { --ink:#1d1b2e; --muted:#6b6785; --line:#e4e1f0; --violet:#6d28d9; --green:#15803d; --amber:#b45309; --red:#b91c1c; --bg:#fbfaff; }
  * { box-sizing: border-box; }
  body { margin: 0; background: var(--bg); color: var(--ink); font: 14px/1.5 system-ui, -apple-system, "Segoe UI", sans-serif; }
  main { max-width: 920px; margin: 0 auto; padding: 32px 20px 48px; }
  .brand { color: var(--violet); font-weight: 700; letter-spacing: .04em; font-size: 12px; text-transform: uppercase; }
  h1 { font-size: 22px; margin: 4px 0 4px; }
  h2 { font-size: 15px; margin: 28px 0 10px; padding-bottom: 6px; border-bottom: 1px solid var(--line); }
  .meta { color: var(--muted); }
  .badge { display: inline-block; padding: 1px 8px; border-radius: 99px; font-size: 12px; font-weight: 600; }
  .badge.done { background: #dcfce7; color: var(--green); } .badge.stopped { background: #fee2e2; color: var(--red); }
  .stats { display: grid; grid-template-columns: repeat(auto-fit, minmax(120px, 1fr)); gap: 10px; margin-top: 16px; }
  .stats div { background: #fff; border: 1px solid var(--line); border-radius: 10px; padding: 10px 12px; }
  .stats b { display: block; font-size: 20px; } .stats span { color: var(--muted); font-size: 12px; }
  .box { background: #fff; border: 1px solid var(--line); border-radius: 10px; padding: 12px 14px; }
  pre { white-space: pre-wrap; word-break: break-word; margin: 0; font: 13px/1.5 ui-monospace, Consolas, monospace; }
  ul { margin: 0; padding-left: 0; list-style: none; } li { padding: 3px 0; }
  .tick { display: inline-block; width: 18px; color: var(--green); font-weight: 700; } .open { color: var(--red); }
  table { width: 100%; border-collapse: collapse; background: #fff; border: 1px solid var(--line); border-radius: 10px; overflow: hidden; }
  th, td { text-align: left; padding: 8px 10px; border-bottom: 1px solid var(--line); vertical-align: top; }
  th { font-size: 12px; color: var(--muted); font-weight: 600; background: #f6f4fd; }
  tr.error td:nth-child(4) { color: var(--red); } tr.ok td:nth-child(4) { color: var(--green); } tr.declined td:nth-child(4) { color: var(--amber); }
  .tool { color: var(--muted); font: 11px ui-monospace, Consolas, monospace; } .note { color: var(--muted); font-size: 12px; margin-top: 2px; }
  .tier { font-size: 11.5px; padding: 1px 7px; border-radius: 99px; white-space: nowrap; }
  .tier.safe { background: #dcfce7; color: var(--green); } .tier.mutating { background: #dbeafe; color: #1d4ed8; } .tier.privileged { background: #fef3c7; color: var(--amber); }
  .mark { font-size: 11.5px; padding: 1px 7px; border-radius: 99px; } .mark.new { background: #dcfce7; color: var(--green); }
  .mark.edited { background: #dbeafe; color: #1d4ed8; } .mark.deleted { background: #fee2e2; color: var(--red); }
  footer { margin-top: 32px; color: var(--muted); font-size: 12px; }
  @media print { body { background: #fff; } main { padding: 0; } }
       ${MARKDOWN_REPORT_CSS}
</style></head>
<body><main>
  <div class="brand">AI CoWorker · run report</div>
  <h1>${esc(d.goal || "Agent run")}</h1>
  <div class="meta"><span class="badge ${d.outcome}">${d.outcome === "done" ? "Finished" : "Stopped"}</span>
    · ${esc(fmtDate(d.startedAt))} · ${d.seconds.toFixed(1)} s${d.replay ? " · from a saved replay" : ""}</div>
  <div class="stats">
    <div><b>${d.cards.length}</b><span>actions</span></div>
    <div><b>${tiers.safe}</b><span>read-only</span></div>
    <div><b>${tiers.mutating}</b><span>changed files (snapshotted)</span></div>
    <div><b>${tiers.privileged}</b><span>needed approval</span></div>
    <div><b>${d.files.length}</b><span>files changed</span></div>
  </div>
  ${d.modelNote ? `<h2>Model</h2><div class="box">${esc(d.modelNote)}</div>` : ""}
  ${plan.length ? `<h2>Plan (${plan.filter((x) => x.done).length}/${plan.length} done)</h2><div class="box"><ul>${plan
      .map((x) => `<li><span class="tick ${x.done ? "" : "open"}">${x.done ? "✓" : "○"}</span>${esc(x.text)}</li>`).join("")}</ul></div>` : ""}
  ${checks.length ? `<h2>Backend checks</h2><div class="box"><ul>${checks
      .map((c) => `<li><span class="tick ${c.status === "ok" ? "" : "open"}">${c.status === "ok" ? "✓" : "!"}</span>${esc(c.preview)}</li>`).join("")}</ul></div>` : ""}
  <h2>Steps</h2>
  <table><thead><tr><th>#</th><th>Action</th><th>Tier (enforced by the backend)</th><th>Result</th><th>Time</th></tr></thead><tbody>${stepRows || `<tr><td colspan="5">No tool calls.</td></tr>`}</tbody></table>
  <h2>Files changed</h2>
  <div class="box">${fileRows ? `<ul>${fileRows}</ul>` : "No files changed."}</div>
  <h2>${d.outcome === "done" ? "Final answer" : "Why it stopped"}</h2>
       <div class="box">${d.outcome === "done" ? markdownToHtml(d.answer) : `<pre>${esc(d.answer)}</pre>`}</div>
  <footer>Generated by AI CoWorker. Tiers are enforced in the backend (safe = read-only, mutating = snapshotted before it runs, privileged = blocked until approved). The full audit log is in the workspace's .aicoworker folder.${approvals.length ? ` Approvals in this run: ${approvals.filter(Boolean).length} approved, ${approvals.filter((x) => !x).length} declined.` : ""}</footer>
</main></body></html>`;
}

function friendlyReason(r: string): string {
  if (/429|rate.?limit|Too Many Requests/i.test(r))
    return "The AI provider's free-tier rate limit was reached (HTTP 429), so the run paused here.\nEverything done so far is saved (see the steps on the left). Wait a bit, or try again tomorrow if the daily quota is used up.";
  if (/Model call failed|error sending request|dns|timed out/i.test(r))
    return "Couldn't reach the AI provider (network problem). Check your internet connection and run it again.\n\nDetails: " + r;
  return r;
}

// ---------- main ----------
export default function LiveRun(props: Props) {
  const { goal, workspaceRoot, running, finalAnswer, status, pendingConfirmation, onApprove, onDecline } = props;
  const runIdRef = useRef(props.runId);
  runIdRef.current = props.runId;
  const [open, setOpen] = useState(false);
  const [cards, setCards] = useState<Card[]>([]);
  const [phase, setPhase] = useState<Phase>("idle");
  const [steps, setSteps] = useState(0);
  const [stopReason, setStopReason] = useState<string | null>(null);
  const [answerText, setAnswerText] = useState<string | null>(null);
  const [modelNote, setModelNote] = useState<string | null>(null);
  const [focusId, setFocusId] = useState<string | null>(null);
  const [follow, setFollow] = useState(true);
  const [startedAt, setStartedAt] = useState<number | null>(null);
  const [endedAt, setEndedAt] = useState<number | null>(null);
  const [now, setNow] = useState(Date.now());
  const [baseline, setBaseline] = useState<Map<string, FileInfo>>(new Map());
  const [current, setCurrent] = useState<Map<string, FileInfo>>(new Map());
  const [undo, setUndo] = useState<"idle" | "confirm" | "working" | "undone" | "error">("idle");
  const [undoMsg, setUndoMsg] = useState("");
  const [reportMsg, setReportMsg] = useState("");

  // replay
  const [mode, setMode] = useState<"live" | "replay">("live");
  const [showList, setShowList] = useState(false);
  const [replay, setReplay] = useState<Recording | null>(null);
  const [replayIdx, setReplayIdx] = useState(0);
  const [playing, setPlaying] = useState(false);
  const [speed, setSpeed] = useState(1);
  const [decisions, setDecisions] = useState<Record<string, boolean>>({});

  const scanSeq = useRef(0);
  const wasRunning = useRef(false);
  const timelineEnd = useRef<HTMLDivElement>(null);
  const followRef = useRef(follow);
  followRef.current = follow;
  const modeRef = useRef(mode);
  modeRef.current = mode;
  const rec = useRef<Recording | null>(null); // the live run being recorded
  const waitingCard = useRef<string | null>(null);

  const record = (e: RecEvent) => {
    if (rec.current && modeRef.current === "live") rec.current.events.push({ t: Date.now() - rec.current.started_at, e });
  };

  function resetView() {
    setUndo("idle"); setUndoMsg(""); setReportMsg(""); setAnswerText(null); setDecisions({}); setModelNote(null);
    setCards([]); setSteps(0); setStopReason(null); setFocusId(null); setFollow(true);
    setBaseline(new Map()); setCurrent(new Map());
  }

  // One place that turns an event into screen state — used by BOTH the live stream and replay.
  function apply(e: RecEvent) {
    switch (e.kind) {
      case "thinking":
        setSteps((s) => s + 1);
        setPhase("thinking");
        break;
      case "tool_started":
        setPhase("acting");
        setCards((cs) => {
          const i = cs.findIndex((c) => c.id === e.call_id);
          const card: Card = { id: e.call_id, name: e.name, args: e.arguments, tier: e.tier, status: "running", preview: "" };
          if (i >= 0) { const copy = [...cs]; copy[i] = card; return copy; } // resumed after approval
          return [...cs, card];
        });
        setFocusId((f) => (followRef.current ? e.call_id : f));
        break;
      case "tool_finished":
        setCards((cs) => cs.map((c) => (c.id === e.call_id ? { ...c, status: e.ok ? "ok" : "error", preview: e.preview, durationMs: e.duration_ms } : c)));
        break;
      case "needs_confirmation":
        setPhase("waiting");
        setCards((cs) => {
          const copy = [...cs];
          for (let i = copy.length - 1; i >= 0; i--) {
            if (copy[i].name === e.name && copy[i].status === "running") {
              copy[i] = { ...copy[i], status: "waiting" };
              waitingCard.current = copy[i].id;
              break;
            }
          }
          return copy;
        });
        break;
      case "answer":
        setPhase("done");
        setAnswerText(e.text);
        break;
      case "stopped":
        setPhase("stopped");
        setStopReason(e.reason);
        break;
      case "model_switched":
        setModelNote(`⚡ Daily limit reached on ${e.from} — continuing on backup model ${e.to}`);
        break;
      case "tree": {
        const m = eventToTree(e);
        if (e.baseline) { setBaseline(m); setCurrent((c) => (c.size ? c : m)); }
        else setCurrent(m);
        break;
      }
      case "decision": {
        const id = waitingCard.current;
        if (id) setDecisions((d) => ({ ...d, [id]: e.approved }));
        if (!e.approved) setCards((cs) => cs.map((c) => (c.status === "waiting" ? { ...c, status: "declined" } : c)));
        break;
      }
    }
  }

  const refreshTree = async (asBaseline = false) => {
    if (!workspaceRoot || modeRef.current === "replay") return;
    const seq = ++scanSeq.current;
    const m = await scanWorkspace(workspaceRoot);
    // The "before" picture must never be dropped: when the backend emits an event
    // right at the start (e.g. "Asking for a plan first"), a newer scan used to
    // cancel this one and every file then showed up as "new".
    if (asBaseline) { record(treeToEvent(m, true)); setBaseline(m); }
    if (seq !== scanSeq.current) return; // a newer scan started
    if (!asBaseline) record(treeToEvent(m, false));
    setCurrent(m);
  };

  // ---- Undo / Redo the whole run, using the shadow-git snapshots ----
  // Every mutating/privileged action snapshots the workspace BEFORE it runs, so the
  // oldest snapshot taken during this run = the workspace exactly as it was before the run.
  async function undoRun() {
    setUndo("working");
    try {
      const snaps = await invoke<SnapshotRecord[]>("list_snapshots_tool", { workspaceRoot }); // newest first
      const since = Math.floor((startedAt ?? Date.now()) / 1000);
      const inRun = snaps.filter((x) => x.timestamp_unix >= since && !/^(before )?restore_snapshot/.test(x.message));
      const first = inRun[inRun.length - 1];
      if (!first) { setUndo("error"); setUndoMsg("This run didn't change any files, so there's nothing to undo."); return; }
      await invoke("restore_snapshot_tool", { workspaceRoot, commitHash: first.commit_hash, confirmed: true });
      const m = await scanWorkspace(workspaceRoot);
      setBaseline(m); setCurrent(m);
      setUndo("undone");
      setUndoMsg("The workspace is back to exactly how it was before this run. Files the run created are gone and anything it deleted is back.");
    } catch (err) {
      setUndo("error"); setUndoMsg(`Undo failed: ${err}`);
    }
  }

  async function redoRun() {
    setUndo("working");
    try {
      const snaps = await invoke<SnapshotRecord[]>("list_snapshots_tool", { workspaceRoot });
      const r = snaps.find((x) => x.message.startsWith("before restore_snapshot"));
      if (!r) { setUndo("error"); setUndoMsg("Couldn't find the state to redo."); return; }
      await invoke("restore_snapshot_tool", { workspaceRoot, commitHash: r.commit_hash, confirmed: true });
      await refreshTree();
      setUndo("idle"); setUndoMsg("Redone: the run's changes are back.");
    } catch (err) {
      setUndo("error"); setUndoMsg(`Redo failed: ${err}`);
    }
  }

  // approve / decline also go into the recording
  const approve = () => { record({ kind: "decision", approved: true }); if (waitingCard.current) setDecisions((d) => ({ ...d, [waitingCard.current!]: true })); onApprove(); };
  const decline = () => { record({ kind: "decision", approved: false }); onDecline(); };

  // a live run starts / ends (layout effect = before any event can land)
  useLayoutEffect(() => {
    if (running && !wasRunning.current) {
      setMode("live"); setPlaying(false); setReplay(null); setShowList(false);
      resetView();
      const t0 = Date.now();
      rec.current = { version: 1, goal, workspace: workspaceRoot, started_at: t0, events: [] };
      setPhase("thinking"); setStartedAt(t0); setEndedAt(null); setOpen(true);
      refreshTree(true);
    }
    if (!running && wasRunning.current) {
      setEndedAt(Date.now());
      // declined (or errored) while waiting
      setCards((cs) => cs.map((c) => (c.status === "waiting" ? { ...c, status: "declined" } : c.status === "running" ? { ...c, status: "error" } : c)));
      setPhase((p) => (p === "done" ? p : "stopped"));
      refreshTree();
      // save the recording once the final file scan has landed
      const r = rec.current;
      rec.current = r; // keep recording the final tree
      setTimeout(() => {
        if (r && r.events.length > 0) invoke("save_recording_tool", { content: JSON.stringify({ ...r, run_id: runIdRef.current ?? undefined }) }).catch(() => { });
        if (rec.current === r) rec.current = null;
      }, 2500);
    }
    wasRunning.current = running;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [running]);

  // the live event stream
  useEffect(() => {
    let cancelled = false;
    let unlisten: (() => void) | undefined;
    listen<AgentEvent>("agent-event", ({ payload: e }) => {
      if (modeRef.current === "replay") return; // a replay owns the screen
      record(e);
      apply(e);
      if (e.kind === "tool_finished" || e.kind === "answer") refreshTree();
      if (e.kind === "answer" || e.kind === "stopped") setEndedAt(Date.now());
    }).then((u) => { if (cancelled) u(); else unlisten = u; });
    return () => { cancelled = true; unlisten?.(); };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [workspaceRoot]);

  // History view: "Watch replay"
  useEffect(() => {
    if (!props.replayFile) return;
    if (!running) startReplay(props.replayFile);
    props.onReplayHandled?.();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [props.replayFile]);

  // ---- replay player ----
  async function startReplay(file: string) {
    try {
      const r = JSON.parse(await invoke<string>("load_recording_tool", { file })) as Recording;
      setShowList(false);
      setMode("replay");
      resetView();
      waitingCard.current = null;
      setReplay(r); setReplayIdx(0); setPhase("thinking"); setStartedAt(null); setEndedAt(null);
      setPlaying(true); setOpen(true);
    } catch (err) {
      alert(`Couldn't load that recording: ${err}`);
    }
  }

  function restartReplay() {
    if (!replay) return;
    resetView(); waitingCard.current = null;
    setReplayIdx(0); setPhase("thinking"); setPlaying(true);
  }

  function exitReplay() {
    setPlaying(false); setReplay(null); setMode("live"); resetView(); setPhase("idle"); setOpen(false);
  }

  useEffect(() => {
    if (mode !== "replay" || !playing || !replay) return;
    if (replayIdx >= replay.events.length) { setPlaying(false); return; }
    const prevT = replayIdx > 0 ? replay.events[replayIdx - 1].t : 0;
    const gap = Math.min(Math.max(replay.events[replayIdx].t - prevT, 0), MAX_REPLAY_GAP_MS) / speed;
    const timer = setTimeout(() => {
      apply(replay.events[replayIdx].e);
      setReplayIdx((i) => i + 1);
    }, gap);
    return () => clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mode, playing, replayIdx, speed, replay]);

  // ticking clock while running
  useEffect(() => {
    if (!running) return;
    const t = setInterval(() => setNow(Date.now()), 250);
    return () => clearInterval(t);
  }, [running]);

  useEffect(() => { timelineEnd.current?.scrollIntoView({ behavior: "smooth", block: "end" }); }, [cards.length, phase]);

  // which files changed during this run
  const { marks, ghosts } = useMemo(() => {
    const marks = new Map<string, FileMark>();
    const ghosts = new Map<string, FileInfo>();
    if (baseline.size === 0 && current.size === 0) return { marks, ghosts };
    for (const [p, info] of current) {
      const b = baseline.get(p);
      if (!b) marks.set(p, "new");
      else if (!info.isDir && (b.size !== info.size || b.mtime !== info.mtime)) marks.set(p, "edited");
    }
    for (const [p, info] of baseline) {
      if (!current.has(p)) { marks.set(p, "deleted"); ghosts.set(p, info); }
    }
    return { marks, ghosts };
  }, [baseline, current]);

  const isReplay = mode === "replay" && replay !== null;
  const replayDone = isReplay && replayIdx >= replay.events.length;
  const active = isReplay ? !replayDone : running; // "is the run in progress" for the screen
  const tree = useMemo(() => buildTree(current, marks, ghosts), [current, marks, ghosts]);
  const changedFiles = [...marks.entries()].filter(([p]) => !(current.get(p)?.isDir ?? ghosts.get(p)?.isDir));
  const activeCard = cards.find((c) => c.id === focusId) ?? cards[cards.length - 1];
  const plan = [...cards].reverse().find((c) => c.name === "update_checklist" && c.status === "ok")?.args?.items;
  const activePaths = new Set(cards.filter((c) => c.status === "running" || c.status === "waiting").flatMap((c) => pathsOf(c.name, c.args)));
  const elapsed = isReplay
    ? (replayIdx > 0 ? replay.events[replayIdx - 1].t : 0) / 1000
    : startedAt ? ((endedAt ?? now) - startedAt) / 1000 : 0;
  const shownGoal = isReplay ? replay.goal : goal;
  const shownAnswer = answerText ?? finalAnswer ?? "";
  const progress = isReplay && replay.events.length ? (replayIdx / replay.events.length) * 100 : 0;

  const changedSomething = cards.some((c) => c.status === "ok" && c.tier !== "safe");
  const undoBar = !isReplay && !running && changedSomething ? (
    <div className="lr-undo">
      {undo === "idle" && (
        <button className="lr-btn lr-btn-undo" onClick={() => setUndo("confirm")}>↶ Undo this run</button>
      )}
      {undo === "confirm" && (
        <>
          <span>Put the workspace back to how it was before this run?</span>
          <button className="lr-btn lr-btn-ok" onClick={undoRun}>Yes, undo</button>
          <button className="lr-btn lr-btn-no" onClick={() => setUndo("idle")}>Cancel</button>
        </>
      )}
      {undo === "working" && <span className="lr-muted"><span className="lr-spinner" /> restoring snapshot…</span>}
      {undo === "undone" && (
        <button className="lr-btn lr-btn-undo" onClick={redoRun}>↷ Redo</button>
      )}
      {undoMsg && <div className="lr-undo-msg">{undoMsg}</div>}
    </div>
  ) : null;

  async function exportReport() {
    const start = isReplay ? replay!.started_at : rec.current?.started_at ?? startedAt ?? Date.now();
    const html = buildReport({
      goal: shownGoal, startedAt: start, seconds: elapsed, outcome: phase === "done" ? "done" : "stopped",
      answer: phase === "done" ? shownAnswer : friendlyReason(stopReason ?? status),
      cards, plan, files: changedFiles, decisions, modelNote, replay: isReplay,
    });
    try {
      const path = await invoke<string>("save_report_tool", { html, startedAt: start });
      setReportMsg(`Saved and opened: ${path}`);
    } catch (err) {
      setReportMsg(`Couldn't save the report: ${err}`);
    }
  }
  const reportBar = !active && cards.length > 0 ? (
    <div className="lr-report">
      <button className="lr-btn lr-btn-undo" onClick={exportReport}>📄 Export report</button>
      {reportMsg && <div className="lr-undo-msg">{reportMsg}</div>}
    </div>
  ) : null;

  // what goes where Approve/Decline would be: real buttons live, the recorded choice in a replay
  const confirmArea = (c: Card) => {
    if (isReplay) {
      const d = decisions[c.id];
      return d === undefined ? null : <span className={`lr-decision ${d ? "yes" : "no"}`}>{d ? "✓ You approved" : "⊘ You declined"}</span>;
    }
    if (c.status === "waiting" && pendingConfirmation)
      return (
        <div className="lr-confirm" onClick={(ev) => ev.stopPropagation()}>
          <button className="lr-btn lr-btn-ok" onClick={approve}>Approve</button>
          <button className="lr-btn lr-btn-no" onClick={decline}>Decline</button>
        </div>
      );
    if (decisions[c.id] !== undefined) return <span className={`lr-decision ${decisions[c.id] ? "yes" : "no"}`}>{decisions[c.id] ? "✓ You approved" : "⊘ You declined"}</span>;
    return null;
  };

  const phaseText: Record<Phase, string> = {
    idle: "Ready",
    thinking: `Thinking · step ${steps || 1}`,
    acting: activeCard ? describe(activeCard.name, activeCard.args) : "Working",
    waiting: isReplay ? "Waiting for approval" : "Waiting for your approval",
    done: "Done",
    stopped: "Stopped",
  };

  if (showList) return <ReplayList onPick={startReplay} onClose={() => setShowList(false)} />;

  if (!open) {
    return (
      <div className="lr-pills">
        <button className="lr-pill lr-pill-replay" onClick={() => setShowList(true)} title="Replay a recorded run">▶ Replays</button>
        {(cards.length > 0 || running) && (
          <button className={`lr-pill lr-phase-${phase}`} onClick={() => setOpen(true)}>
            <span className="lr-orb-mini" /> Live view {running ? `· ${phaseText[phase]}` : ""}
          </button>
        )}
      </div>
    );
  }

  return (
    <div className="lr-overlay">
      <div className={`lr-shell lr-phase-${phase}`}>
        {/* header */}
        <header className="lr-header">
          <div className={`lr-orb lr-orb-${phase}`}><span /></div>
          <div className="lr-head-text">
            <div className="lr-goal" title={shownGoal}>
              {isReplay && <span className="lr-replay-badge">REPLAY</span>}
              {shownGoal || "Agent run"}
            </div>
            <div className="lr-phase">
              {phaseText[phase]}
              {isReplay && <span className="lr-muted"> · recorded {fmtDate(replay.started_at)}</span>}
            </div>
          </div>
          {isReplay && (
            <div className="lr-player">
              {replayDone ? (
                <button className="lr-btn lr-btn-undo" onClick={restartReplay}>↺ Replay again</button>
              ) : (
                <button className="lr-btn lr-btn-undo" onClick={() => setPlaying((p) => !p)}>{playing ? "⏸ Pause" : "▶ Play"}</button>
              )}
              {SPEEDS.map((s) => (
                <button key={s} className={`lr-speed ${speed === s ? "on" : ""}`} onClick={() => setSpeed(s)}>{s}×</button>
              ))}
            </div>
          )}
          <div className="lr-stats">
            <div><b>{elapsed.toFixed(1)}s</b><span>time</span></div>
            <div><b>{steps}</b><span>steps</span></div>
            <div><b>{cards.length}</b><span>actions</span></div>
            <div><b>{changedFiles.length}</b><span>files changed</span></div>
          </div>
          <button className="lr-close" onClick={isReplay ? exitReplay : () => setOpen(false)} title={isReplay ? "Exit replay" : "Hide live view"}>✕</button>
        </header>
        {isReplay && <div className="lr-progress">
          {modelNote && <div className="lr-model-note">{modelNote}</div>}
          <div style={{ width: `${progress}%` }} /></div>}

        <div className="lr-body">
          {/* timeline */}
          <section className="lr-col lr-timeline">
            <div className="lr-col-title">Steps</div>
            {Array.isArray(plan) && plan.length > 0 && <Checklist items={plan} pinned />}
            {cards.map((c, i) => (
              <div
                key={c.id}
                className={`lr-card lr-card-${c.status} ${activeCard?.id === c.id ? "lr-card-focus" : ""}`}
                onClick={() => { setFocusId(c.id); setFollow(false); }}
              >
                <div className="lr-card-top">
                  <span className="lr-step-num">{i + 1}</span>
                  <span className="lr-card-icon">{icon(c.name)}</span>
                  <span className="lr-card-title">{describe(c.name, c.args)}</span>
                  <span className={`lr-state lr-state-${c.status}`}>
                    {c.status === "running" ? <span className="lr-spinner" /> : c.status === "ok" ? "✓" : c.status === "waiting" ? "⏸" : c.status === "declined" ? "⊘" : "✕"}
                  </span>
                </div>
                <div className="lr-card-meta">
                  <span className={`lr-tier lr-tier-${c.tier}`}>{TIER_LABEL[c.tier] ?? c.tier}</span>
                  {c.durationMs !== undefined && <span className="lr-muted">{fmtMs(c.durationMs)}</span>}
                </div>
                {c.status === "error" && c.preview && <div className="lr-card-err">{c.preview.slice(0, 160)}</div>}
                {confirmArea(c)}
              </div>
            ))}
            {phase === "thinking" && active && (
              <div className="lr-card lr-thinking"><span className="lr-shimmer">Thinking about the next step…</span></div>
            )}
            <div ref={timelineEnd} />
          </section>

          {/* stage */}
          <section className="lr-col lr-stage">
            <div className="lr-col-title">
              {isReplay ? "Replay" : "Live"}
              {!follow && <button className="lr-follow" onClick={() => { setFollow(true); setFocusId(null); }}>follow live ⟳</button>}
            </div>
            <div className="lr-stage-inner">
              {phase === "done" && follow ? (
                <div className="lr-done">
                  <div className="lr-done-check">✓</div>
                  <div className="lr-done-title">Finished in {elapsed.toFixed(1)}s</div>
                  <Markdown className="lr-answer" text={shownAnswer} />
                  {changedFiles.length > 0 && (
                    <div className="lr-chips">
                      {changedFiles.map(([p, m]) => <span key={p} className={`lr-chip lr-badge-${m}`}>{m} · {p}</span>)}
                    </div>
                  )}
                  {undoBar}
                  {reportBar}
                </div>
              ) : phase === "stopped" && follow && !active ? (
                <div className="lr-done lr-stopped">
                  <div className="lr-done-check">!</div>
                  <div className="lr-done-title">Run stopped</div>
                  <pre className="lr-answer">{friendlyReason(stopReason ?? status)}</pre>
                  {undoBar}
                  {reportBar}
                </div>
              ) : activeCard ? (
                <>
                  <div className="lr-stage-head">
                    <span>{icon(activeCard.name)} {describe(activeCard.name, activeCard.args)}</span>
                    <span className={`lr-tier lr-tier-${activeCard.tier}`}>{TIER_LABEL[activeCard.tier] ?? activeCard.tier}</span>
                  </div>
                  <Stage card={activeCard} root={isReplay ? replay.workspace : workspaceRoot} />
                  {activeCard.status === "waiting" && !isReplay && pendingConfirmation && (
                    <div className="lr-approval">
                      <div><b>AI CoWorker wants to do something that needs your OK.</b><br />The backend blocked it until you decide.</div>
                      <div className="lr-confirm">
                        <button className="lr-btn lr-btn-ok" onClick={approve}>Approve</button>
                        <button className="lr-btn lr-btn-no" onClick={decline}>Decline</button>
                      </div>
                    </div>
                  )}
                  {activeCard.status === "waiting" && isReplay && (
                    <div className="lr-approval"><div><b>Paused for approval.</b> The backend blocked this action until the user decided.</div></div>
                  )}
                </>
              ) : (
                <div className="lr-empty"><div className={`lr-orb lr-orb-big lr-orb-${phase}`}><span /></div><div>Planning…</div></div>
              )}
            </div>
          </section>

          {/* files */}
          <section className="lr-col lr-files">
            <div className="lr-col-title">Workspace</div>
            <div className="lr-tree">
              {tree.length ? <Tree nodes={tree} active={activePaths} /> : <div className="lr-muted">empty folder</div>}
            </div>
          </section>
        </div>
      </div>
    </div>
  );
}

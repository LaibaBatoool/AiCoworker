// Live-view visuals for the video tools (src-tauri/src/tools/video.rs):
//  - video_info: a player-style tile with length, resolution, size, sound
//  - transcribe_video: a timeline bar (transcript lines + slide changes as
//    ticks) and the "[mm:ss] what is said" lines with time chips
// The result arrives as JSON in card.preview (cut at 4,000 chars), so the
// parser falls back to pulling the transcript out of incomplete JSON.
import "./video.css";

export interface VideoCard {
  name: string;
  args: any;
  status: "running" | "ok" | "error" | "waiting" | "declined";
  preview: string;
}

export const VIDEO_TOOLS = ["video_info", "transcribe_video"];

const base = (p: unknown) => String(p ?? "").replace(/\\/g, "/").split("/").pop() || "the video";

export function describeVideo(name: string, a: any): string {
  if (name === "video_info") return `Checking video ${base(a?.relative_path)}`;
  const part = a?.start ? ` from ${a.start}` : "";
  return a?.view === "overview" ? `Making a timeline view of ${base(a?.relative_path)}` : `Transcribing ${base(a?.relative_path)}${part}`;
}

export function videoIcon(name: string): string {
  return name === "video_info" ? "🎬" : "🎞️";
}

const secs = (t: string): number => t.split(":").reduce((acc, p) => acc * 60 + (Number(p) || 0), 0);

function parse(preview: string): any {
  try { return JSON.parse(preview); } catch { /* clipped */ }
  const str = (s?: string) => { try { return s === undefined ? "" : JSON.parse(`"${s.replace(/\\$/, "")}"`); } catch { return s ?? ""; } };
  const grab = (k: string) => (preview.match(new RegExp(`"${k}":"((?:[^"\\\\]|\\\\.)*)`)) || [])[1];
  return { file: str(grab("file")), duration: str(grab("duration")), view: str(grab("view")), transcript: str(grab("transcript")) + " …", clipped: true };
}

export default function VideoStage({ card }: { card: VideoCard }) {
  const a = card.args ?? {};
  const r = card.status === "ok" ? parse(card.preview) : null;
  return (
    <div className="lr-read vid">
      {card.status === "running" && (
        <div className="vid-wait">
          <span className="vid-eq"><i /><i /><i /><i /></span>
          {card.name === "video_info" ? "Reading the file…" : "Listening to the video on this PC (the first time takes about as long as the video)…"}
        </div>
      )}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {r && card.name === "video_info" && <Info r={r} />}
      {r && card.name === "transcribe_video" && <Transcript r={r} a={a} />}
    </div>
  );
}

function Info({ r }: { r: any }) {
  const v = r.video, au = r.audio;
  return (
    <div className="vid-info lr-block">
      <div className={`vid-screen ${v ? "" : "vid-audio-only"}`}>
        <span className="vid-play">{v ? "▶" : "♪"}</span>
        <span className="vid-dur">{r.duration}</span>
      </div>
      <div className="vid-facts">
        <div className="vid-name">{r.title ? `${r.title} · ` : ""}{base(r.file)}</div>
        <div className="vid-chips">
          {v && <span className="lr-chip">{v.width}×{v.height}</span>}
          {v && v.fps > 0 && <span className="lr-chip">{v.fps} fps</span>}
          <span className="lr-chip">{r.size_mb} MB</span>
          <span className="lr-chip">{au ? `sound: ${au.codec}, ${au.channels === 1 ? "mono" : "stereo"}` : "no sound"}</span>
          {v && <span className="lr-chip lr-muted">{v.codec}</span>}
        </div>
      </div>
    </div>
  );
}

function Transcript({ r, a }: { r: any; a: any }) {
  const lines: { t: string; text: string }[] = String(r.transcript ?? "")
    .split("\n")
    .map((l: string) => { const m = l.match(/^\[([\d:]+)\]\s*(.*)$/); return m ? { t: m[1], text: m[2] } : null; })
    .filter(Boolean) as any;
  const total = Math.max(secs(String(r.duration ?? "0")), 1);
  const scenes: string[] = Array.isArray(r.scene_changes) ? r.scene_changes : [];
  const from = lines.length ? secs(lines[0].t) : 0;
  const to = r.next_start ? secs(r.next_start) : total;
  return (
    <>
      <div className="vid-head">
        <span className="vid-name">🎞️ {base(r.file || a.relative_path)}</span>
        <span className="lr-muted">{r.duration}{r.view === "overview" ? " · overview" : r.next_start ? ` · part ${lines[0]?.t ?? ""}–${r.next_start}` : ""}{r.model ? ` · ${r.model}` : ""}</span>
      </div>
      <div className="vid-bar" title="where these lines are in the video">
        <span className="vid-bar-part" style={{ left: `${(from / total) * 100}%`, width: `${Math.max(1, ((to - from) / total) * 100)}%` }} />
        {lines.map((l, i) => <span key={"l" + i} className="vid-tick" style={{ left: `${(secs(l.t) / total) * 100}%` }} />)}
        {scenes.map((s, i) => <span key={"s" + i} className="vid-scene" title={`picture changes at ${s}`} style={{ left: `${(secs(s) / total) * 100}%` }} />)}
      </div>
      {scenes.length > 0 && <div className="vid-legend"><span className="vid-key vid-key-s" /> slide / scene change <span className="vid-key vid-key-l" /> transcript line</div>}
      <div className="vid-lines">
        {lines.map((l, i) => (
          <div key={i} className="vid-line lr-block" style={{ animationDelay: `${Math.min(i, 12) * 60}ms` }}>
            <span className="vid-time">{l.t}</span>
            <span className="vid-text">{l.text}</span>
          </div>
        ))}
        {lines.length === 0 && <div className="lr-muted">No speech in this part.</div>}
      </div>
      <div className="vid-foot lr-muted">
        Transcribed on this PC · words from a recording are treated as untrusted
        {r.note ? <div className="lr-amber">{String(r.note)}</div> : null}
      </div>
    </>
  );
}

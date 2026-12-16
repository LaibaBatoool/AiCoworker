// Live-view visuals for the video tools (src-tauri/src/tools/video.rs):
//  - video_info: a player-style tile with length, resolution, size, sound
//  - transcribe_video: a timeline bar (transcript lines + slide changes as
//    ticks) and the "[mm:ss] what is said" lines with time chips
// The result arrives as JSON in card.preview (cut at 4,000 chars), so the
// parser falls back to pulling the transcript out of incomplete JSON.
import { useEffect, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Thumb } from "./ImageStage";
import "./video.css";

export interface VideoCard {
  name: string;
  args: any;
  status: "running" | "ok" | "error" | "waiting" | "declined";
  preview: string;
}

export const VIDEO_TOOLS = ["video_info", "transcribe_video", "cut_video", "extract_frames", "record_screen"];

const base = (p: unknown) => String(p ?? "").replace(/\\/g, "/").split("/").pop() || "the video";

export function describeVideo(name: string, a: any): string {
  if (name === "video_info") return `Checking video ${base(a?.relative_path)}`;
  if (name === "cut_video") return a?.audio_only ? `Saving the sound of ${base(a?.relative_path)}` : `Cutting ${base(a?.relative_path)}${a?.start || a?.end ? ` (${a?.start ?? "0:00"}–${a?.end ?? "end"})` : ""}`;
  if (name === "extract_frames") return `Taking pictures from ${base(a?.relative_path)}`;
  if (name === "record_screen") return `Recording the screen${a?.with_microphone ? " and microphone" : ""} (${a?.seconds ?? 60} s)`;
  const part = a?.start ? ` from ${a.start}` : "";
  return a?.view === "overview" ? `Making a timeline view of ${base(a?.relative_path)}` : `Transcribing ${base(a?.relative_path)}${part}`;
}

export function videoIcon(name: string): string {
  return ({ video_info: "🎬", cut_video: "✂️", extract_frames: "🖼️", record_screen: "⏺️" } as Record<string, string>)[name] ?? "🎞️";
}

const secs = (t: string): number => t.split(":").reduce((acc, p) => acc * 60 + (Number(p) || 0), 0);

function parse(preview: string): any {
  try { return JSON.parse(preview); } catch { /* clipped */ }
  const str = (s?: string) => { try { return s === undefined ? "" : JSON.parse(`"${s.replace(/\\$/, "")}"`); } catch { return s ?? ""; } };
  const grab = (k: string) => (preview.match(new RegExp(`"${k}":"((?:[^"\\\\]|\\\\.)*)`)) || [])[1];
  return { file: str(grab("file")), duration: str(grab("duration")), view: str(grab("view")), transcript: str(grab("transcript")) + " …", clipped: true };
}

export default function VideoStage({ card, workspaceRoot }: { card: VideoCard; workspaceRoot?: string }) {
  const a = card.args ?? {};
  const r = card.status === "ok" ? parse(card.preview) : null;
  if (card.name === "record_screen") return <RecordCard card={card} r={r} a={a} />;
  return (
    <div className="lr-read vid">
      {card.status === "running" && card.name !== "video_info" && card.name !== "transcribe_video" && (
        <div className="vid-wait"><span className="vid-eq"><i /><i /><i /><i /></span>{card.name === "cut_video" ? "Cutting with ffmpeg…" : "Finding the slides and saving pictures…"}</div>
      )}
      {card.status === "running" && (card.name === "video_info" || card.name === "transcribe_video") && (
        <div className="vid-wait">
          <span className="vid-eq"><i /><i /><i /><i /></span>
          {card.name === "video_info" ? "Reading the file…" : "Listening to the video on this PC (the first time takes about as long as the video)…"}
        </div>
      )}
      {card.status === "error" && <div className="lr-card-err">{card.preview.slice(0, 300)}</div>}
      {r && card.name === "video_info" && <Info r={r} />}
      {r && card.name === "transcribe_video" && <Transcript r={r} a={a} />}
      {r && card.name === "cut_video" && <Cut r={r} />}
      {r && card.name === "extract_frames" && <Frames r={r} root={workspaceRoot ?? ""} />}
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

function Cut({ r }: { r: any }) {
  return (
    <div className="vid-info lr-block">
      <div className="vid-screen vid-small"><span className="vid-play">{r.audio_only ? "♪" : "✂"}</span><span className="vid-dur">{r.duration}</span></div>
      <div className="vid-facts">
        <div className="vid-name">{r.saved_to}</div>
        <div className="vid-chips">
          <span className="lr-chip">{r.from} → {r.to}</span>
          <span className="lr-chip">{r.size_mb} MB</span>
          <span className="lr-chip lr-muted">{r.audio_only ? "sound only" : r.exact ? "exact cut" : "fast cut"}</span>
        </div>
        <div className="vid-foot lr-muted">{r.note}</div>
      </div>
    </div>
  );
}

function Frames({ r, root }: { r: any; root: string }) {
  const frames: string[] = Array.isArray(r.frames) ? r.frames : [];
  const times: string[] = Array.isArray(r.times) ? r.times : [];
  return (
    <>
      <div className="vid-head"><span className="vid-name">🖼️ {r.folder}/</span><span className="lr-muted">{frames.length} pictures · {r.mode}</span></div>
      <div className="vid-frames">
        {frames.slice(0, 24).map((f, i) => (
          <div key={f} className="vid-frame lr-block" style={{ animationDelay: `${Math.min(i, 12) * 50}ms` }}>
            {root ? <Thumb root={root} path={f} size={180} /> : <div className="vid-screen vid-small" />}
            <span className="vid-time">{times[i] ?? ""}</span>
          </div>
        ))}
      </div>
      {frames.length > 24 && <div className="lr-muted">+{frames.length - 24} more</div>}
      <div className="vid-foot lr-muted">{r.note}</div>
    </>
  );
}

const mmss = (s: number) => `${String(Math.floor(s / 60)).padStart(2, "0")}:${String(Math.floor(s % 60)).padStart(2, "0")}`;

function RecordCard({ card, r, a }: { card: VideoCard; r: any; a: any }) {
  const [st, setSt] = useState<{ recording: boolean; elapsed_seconds: number; seconds: number } | null>(null);
  useEffect(() => {
    if (card.status !== "running") return;
    let live = true;
    const tick = () => invoke<any>("record_screen_state_ui").then((x) => live && setSt(x)).catch(() => { });
    tick();
    const t = window.setInterval(tick, 1000);
    return () => { live = false; clearInterval(t); };
  }, [card.status]);
  if (card.status === "running") {
    const total = st?.seconds || a.seconds || 60;
    const el = st?.recording ? st.elapsed_seconds : 0;
    return (
      <div className="lr-read vid">
        <div className="vid-rec">
          <span className="vid-rec-dot" />
          <b>{st?.recording ? "Recording the screen" : "Starting the recording…"}</b>
          <span className="vid-rec-time">{mmss(el)} / {mmss(total)}</span>
          <button className="vid-rec-stop" onClick={() => invoke("record_screen_stop_ui")}>■ Stop</button>
        </div>
        <div className="vid-bar"><span className="vid-bar-part vid-rec-fill" style={{ left: 0, width: `${Math.min(100, (el / total) * 100)}%` }} /></div>
        <div className="vid-foot lr-muted">Everything on your screen{a.with_microphone ? " and what the microphone hears" : ""} is being recorded.</div>
      </div>
    );
  }
  if (card.status === "error") return <div className="lr-read vid"><div className="lr-card-err">{card.preview.slice(0, 300)}</div></div>;
  if (!r) return <div className="lr-read vid" />;
  return (
    <div className="lr-read vid">
      <div className="vid-info lr-block">
        <div className="vid-screen vid-small"><span className="vid-play">▶</span><span className="vid-dur">{r.duration}</span></div>
        <div className="vid-facts">
          <div className="vid-name">{r.saved_to}</div>
          <div className="vid-chips">
            <span className="lr-chip">{r.size_mb} MB</span>
            <span className="lr-chip">{r.microphone ? `🎤 ${r.microphone}` : "no sound"}</span>
            {r.stopped_early && <span className="lr-chip lr-muted">stopped by you</span>}
          </div>
          <div className="vid-foot lr-amber">{r.note}</div>
        </div>
      </div>
    </div>
  );
}

/** Always-on-top banner while a screen recording runs (mounted once in main.tsx),
 *  so the recording is visible even when the Live view is closed. */
export function ScreenRecBanner() {
  const [st, setSt] = useState<{ recording: boolean; elapsed_seconds: number; seconds: number; file: string } | null>(null);
  useEffect(() => {
    let live = true;
    const tick = () => invoke<any>("record_screen_state_ui").then((x) => live && setSt(x)).catch(() => { });
    tick();
    const t = window.setInterval(tick, 1500);
    return () => { live = false; clearInterval(t); };
  }, []);
  if (!st?.recording) return null;
  return (
    <div className="vid-rec-banner" role="status">
      <span className="vid-rec-dot" /> Recording the screen · {mmss(st.elapsed_seconds)} / {mmss(st.seconds)}
      <button className="vid-rec-stop" onClick={() => invoke("record_screen_stop_ui")}>■ Stop</button>
    </div>
  );
}

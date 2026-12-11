// 🎤 Speak a goal instead of typing it. Recording and speech-to-text are
// local (Windows recorder + whisper.cpp in src-tauri/tools/voice.rs).
// The text is only put into the goal box — the user reads it and presses
// Run. A voice command is never run directly (a misheard "delete" must not
// act) and a voice is never used as proof of identity.
import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import "./voice.css";

interface Setup { ready: boolean; message: string; folder: string }
interface Transcript { text: string; audio_seconds: number; took_seconds: number; model: string; translated: boolean; note?: string }

// English first and the default: "any language -> English" makes whisper
// TRANSLATE, which rewords what was said (it guessed the language and
// paraphrased). Use it only when speaking Urdu / mixed Urdu-English.
const MODES = [
  { id: "en", label: "English", language: "en", translate: false },
  { id: "auto-en", label: "Urdu / mixed → English", language: "auto", translate: true },
  { id: "ur", label: "Urdu (Urdu script)", language: "ur", translate: false },
];

export default function VoiceButton({ onText, disabled }: { onText: (t: string) => void; disabled?: boolean }) {
  const [setup, setSetup] = useState<Setup | null>(null);
  const [state, setState] = useState<"idle" | "recording" | "working">("idle");
  const [secs, setSecs] = useState(0);
  const [mode, setMode] = useState(() => { try { return localStorage.getItem("aicw-voice-mode") ?? "en"; } catch { return "en"; } });
  const [msg, setMsg] = useState<string | null>(null);
  const timer = useRef<number | null>(null);

  useEffect(() => { invoke<Setup>("voice_setup_tool").then(setSetup).catch((e) => setSetup({ ready: false, message: String(e), folder: "" })); }, []);
  useEffect(() => () => { if (timer.current) clearInterval(timer.current); }, []);

  async function start() {
    setMsg(null);
    try {
      const s = await invoke<Setup>("voice_setup_tool");
      setSetup(s);
      if (!s.ready) { setMsg(s.message); return; }
      await invoke("voice_start_tool");
      setState("recording");
      setSecs(0);
      timer.current = window.setInterval(async () => {
        setSecs((x) => x + 1);
        try {
          const st = await invoke<{ seconds: number; max_seconds: number; recording: boolean }>("voice_state_tool");
          if (st.recording && st.seconds >= st.max_seconds) stop(); // it stopped itself at the limit
        } catch { /* ignore */ }
      }, 1000);
    } catch (e) {
      setMsg(String(e));
      setState("idle");
    }
  }

  async function stop() {
    if (timer.current) { clearInterval(timer.current); timer.current = null; }
    setState("working");
    const m = MODES.find((x) => x.id === mode) ?? MODES[0];
    try {
      const t = await invoke<Transcript>("voice_stop_tool", { language: m.language, translate: m.translate });
      if (t.text) onText(t.text);
      setMsg(t.text ? `Heard ${t.audio_seconds}s, transcribed in ${t.took_seconds}s (${t.model}). Check the text, then press Run.` : t.note ?? "Nothing was recognised.");
    } catch (e) {
      setMsg(String(e));
    }
    setState("idle");
  }

  async function cancel() {
    if (timer.current) { clearInterval(timer.current); timer.current = null; }
    await invoke("voice_cancel_tool").catch(() => { });
    setState("idle");
    setMsg("Recording thrown away.");
  }

  const mmss = `${Math.floor(secs / 60)}:${String(secs % 60).padStart(2, "0")}`;
  return (
    <div className="vb">
      {state === "idle" && (
        <button className={`vb-mic${setup && !setup.ready ? " vb-off" : ""}`} disabled={disabled} onClick={start}
          title={setup?.ready ? "Speak your goal (local, offline)" : setup?.message ?? "Voice"}>🎤</button>
      )}
      {state === "recording" && (
        <>
          <button className="vb-stop" onClick={stop} title="Stop and transcribe"><span className="vb-dot" /> {mmss} · Stop</button>
          <button className="vb-x" onClick={cancel} title="Throw the recording away">×</button>
        </>
      )}
      {state === "working" && <span className="vb-working"><span className="vb-spin" /> Transcribing…</span>}
      {state === "idle" && (
        <select className="vb-mode" value={mode} onChange={(e) => { setMode(e.target.value); try { localStorage.setItem("aicw-voice-mode", e.target.value); } catch { /* ignore */ } }} title="Spoken language">
          {MODES.map((m) => <option key={m.id} value={m.id}>{m.label}</option>)}
        </select>
      )}
      {msg && <div className="vb-msg" onClick={() => setMsg(null)}>{msg}</div>}
    </div>
  );
}

/** 🔊 Reads a text aloud with Windows' own voices (offline, nothing sent anywhere). */
export function SpeakButton({ text }: { text: string }) {
  const [speaking, setSpeaking] = useState(false);
  if (typeof window === "undefined" || !("speechSynthesis" in window)) return null;
  function toggle() {
    const synth = window.speechSynthesis;
    if (speaking) { synth.cancel(); setSpeaking(false); return; }
    const plain = text.replace(/```[\s\S]*?```/g, " (code) ").replace(/[`*_#>|]/g, "").replace(/\[([^\]]+)\]\([^)]+\)/g, "$1").replace(/\s+/g, " ").slice(0, 4000);
    const u = new SpeechSynthesisUtterance(plain);
    u.onend = () => setSpeaking(false);
    u.onerror = () => setSpeaking(false);
    synth.cancel();
    synth.speak(u);
    setSpeaking(true);
  }
  return <button className="vb-speak" onClick={toggle} title="Read the answer aloud (offline)">{speaking ? "⏹ Stop reading" : "🔊 Read aloud"}</button>;
}

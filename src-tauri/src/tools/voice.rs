//! Voice, fully local: speak a goal instead of typing it, and transcribe
//! audio files in the workspace. Nothing is sent to the internet.
//!
//!  - recording: Windows' own MCI audio recorder (winmm.dll, already part of
//!    Windows — no new crate, no WebView microphone permission)
//!  - speech-to-text: whisper.cpp's whisper-cli.exe + a ggml model file that
//!    the user downloads once into the "whisper" folder (see find_setup)
//!  - every recording is converted here to what whisper-cli needs
//!    (16 kHz, mono, 16-bit WAV) and deleted right after transcription
//!
//! Safety: a transcript is only put into the goal box for the user to read
//! and edit — it is NEVER run automatically (a misheard "delete" must not
//! act), and a voice is never used to prove who the user is (voices can be
//! cloned; Windows Hello stays the only identity check). The agent tool
//! transcribe_audio is safe-tier; its output is spotlighted as untrusted,
//! because spoken words in a recording can carry instructions too.

use serde::Serialize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MAX_RECORD_SECS: u64 = 120;
const MAX_FILE_BYTES: u64 = 300 * 1024 * 1024;
const MAX_AUDIO_SECS: f64 = 60.0 * 60.0;
const WHISPER_TIMEOUT_SECS: u64 = 600;
const MAX_TEXT_CHARS: usize = 40_000;

/// Tests that change AICOWORKER_WHISPER_DIR / AICOWORKER_VIDEO_MOCK run one at a time.
#[cfg(test)]
pub(crate) static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// ---------------------------------------------------------------
// WAV reading + conversion to 16 kHz mono 16-bit (pure, unit-tested)
// ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct Pcm {
    pub rate: u32,
    /// mono samples in -1.0..1.0
    pub samples: Vec<f32>,
}

fn u16le(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}
fn u32le(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]])
}

/// Reads PCM (8/16/24/32-bit int) or 32-bit float WAV, any rate, any channels.
pub fn read_wav(bytes: &[u8]) -> Result<Pcm, String> {
    let bad = |m: &str| Err(format!("Not a usable WAV file: {}.", m));
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return bad("only .wav audio is supported (convert MP3/M4A to WAV first)");
    }
    let (mut fmt, mut data): (Option<(u16, u16, u32, u16)>, Option<&[u8]>) = (None, None);
    let mut i = 12;
    while i + 8 <= bytes.len() {
        let id = &bytes[i..i + 4];
        let size = u32le(bytes, i + 4) as usize;
        let start = i + 8;
        let end = start.saturating_add(size).min(bytes.len());
        if id == b"fmt " && end - start >= 16 {
            let mut tag = u16le(bytes, start);
            if tag == 0xFFFE && end - start >= 26 {
                tag = u16le(bytes, start + 24); // WAVE_FORMAT_EXTENSIBLE: real format in the sub-format GUID
            }
            fmt = Some((tag, u16le(bytes, start + 2), u32le(bytes, start + 4), u16le(bytes, start + 14)));
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
        }
        i = start + size + (size & 1);
    }
    let Some((tag, channels, rate, bits)) = fmt else { return bad("no format chunk") };
    let Some(data) = data else { return bad("no audio data") };
    if channels == 0 || rate < 1000 || rate > 384_000 {
        return bad("strange channel count or sample rate");
    }
    let width = (bits as usize + 7) / 8;
    let frame = width * channels as usize;
    if frame == 0 {
        return bad("zero-size samples");
    }
    let sample = |s: &[u8]| -> Option<f32> {
        Some(match (tag, bits) {
            (1, 8) => (s[0] as f32 - 128.0) / 128.0,
            (1, 16) => i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0,
            (1, 24) => (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0,
            (1, 32) => i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0,
            (3, 32) => f32::from_le_bytes([s[0], s[1], s[2], s[3]]).clamp(-1.0, 1.0),
            _ => return None,
        })
    };
    if !matches!((tag, bits), (1, 8) | (1, 16) | (1, 24) | (1, 32) | (3, 32)) {
        return bad(&format!("format {} with {}-bit samples isn't supported", tag, bits));
    }
    let mut samples = Vec::with_capacity(data.len() / frame);
    for f in data.chunks_exact(frame) {
        let mut sum = 0.0;
        for c in 0..channels as usize {
            sum += sample(&f[c * width..(c + 1) * width]).unwrap_or(0.0);
        }
        samples.push(sum / channels as f32);
    }
    Ok(Pcm { rate, samples })
}

/// Linear-interpolation resampling to 16 kHz (fine for speech).
pub fn to_16k(p: &Pcm) -> Vec<f32> {
    if p.rate == 16_000 || p.samples.is_empty() {
        return p.samples.clone();
    }
    let ratio = p.rate as f64 / 16_000.0;
    let n = ((p.samples.len() as f64) / ratio).floor() as usize;
    (0..n)
        .map(|k| {
            let x = k as f64 * ratio;
            let i = x.floor() as usize;
            let t = (x - i as f64) as f32;
            let a = p.samples[i.min(p.samples.len() - 1)];
            let b = p.samples[(i + 1).min(p.samples.len() - 1)];
            a + (b - a) * t
        })
        .collect()
}

pub fn write_wav_16k(samples: &[f32]) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&16_000u32.to_le_bytes());
    out.extend_from_slice(&32_000u32.to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&((s.clamp(-1.0, 1.0) * 32767.0).round() as i16).to_le_bytes());
    }
    out
}

/// Loudest sample: tells "nothing was heard" apart from a whisper problem.
fn peak(samples: &[f32]) -> f32 {
    samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
}

/// Microphone clean-up before whisper (finding: quiet laptop mics and long
/// silent tails made whisper mishear or invent words):
///  - removes the DC offset some laptop mics add,
///  - cuts silence at the start and end (keeps 0.3 s around the speech),
///  - raises the volume so the loudest part is ~90% (at most 20x),
///  - pads 0.4 s of silence at both ends (whisper misses first/last words
///    that touch the edge of the clip).
pub fn clean_audio(samples: &[f32]) -> Vec<f32> {
    if samples.is_empty() {
        return Vec::new();
    }
    let mean = samples.iter().sum::<f32>() / samples.len() as f32;
    let x: Vec<f32> = samples.iter().map(|s| s - mean).collect();
    // loudness per 20 ms frame
    const FRAME: usize = 320;
    let rms: Vec<f32> = x.chunks(FRAME).map(|c| (c.iter().map(|v| v * v).sum::<f32>() / c.len() as f32).sqrt()).collect();
    let loudest = rms.iter().cloned().fold(0.0f32, f32::max);
    let threshold = (loudest * 0.1).max(0.003);
    let first = rms.iter().position(|r| *r >= threshold).unwrap_or(0);
    let last = rms.iter().rposition(|r| *r >= threshold).unwrap_or(rms.len().saturating_sub(1));
    let keep = 15; // 0.3 s of frames
    let a = first.saturating_sub(keep) * FRAME;
    let b = ((last + 1 + keep) * FRAME).min(x.len());
    let speech = &x[a..b.max(a)];
    let p = peak(speech);
    let gain = if p > 0.0 { (0.9 / p).min(20.0) } else { 1.0 };
    let pad = vec![0.0f32; 6_400]; // 0.4 s at 16 kHz
    pad.iter().cloned().chain(speech.iter().map(|v| v * gain)).chain(pad.iter().cloned()).collect()
}

/// Words the app expects, given to whisper as context for spoken goals so it
/// prefers "docx" over "dog sex", "PDF" over "BTF", "workspace" over "work space".
const DICTATION_PROMPT: &str = "AI CoWorker. Create, rename, move, copy, delete or summarise files and folders in the workspace: PDF, Word, Excel, PowerPoint, docx, xlsx, pptx, CSV, notes.txt. Set a reminder, schedule a task, search the web, change the volume or brightness, transcribe the video.";

// ---------------------------------------------------------------
// whisper.cpp setup + run
// ---------------------------------------------------------------

#[derive(Serialize, Debug, Clone)]
pub struct VoiceSetup {
    pub ready: bool,
    pub folder: String,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub message: String,
}

fn whisper_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(d) = std::env::var("AICOWORKER_WHISPER_DIR") {
        if !d.trim().is_empty() {
            v.push(PathBuf::from(d.trim()));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("whisper")); // dev: src-tauri\whisper
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        v.push(PathBuf::from(la).join("AiCoworker").join("whisper"));
    }
    v
}

fn find_cli(dir: &Path) -> Option<PathBuf> {
    let names = if cfg!(windows) { ["whisper-cli.exe", "main.exe", "whisper.exe"] } else { ["whisper-cli", "main", "whisper"] };
    for base in [dir.to_path_buf(), dir.join("Release"), dir.join("bin")] {
        for n in names {
            let p = base.join(n);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// The model to use: WHISPER_MODEL (a file name in the folder) or the best
/// one present — small > base > tiny (multilingual before English-only).
fn find_model(dir: &Path) -> Option<PathBuf> {
    if let Ok(name) = std::env::var("WHISPER_MODEL") {
        let p = dir.join(name.trim());
        if p.is_file() {
            return Some(p);
        }
    }
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
            n.starts_with("ggml-") && n.ends_with(".bin") && p.metadata().map(|m| m.len() > 1000).unwrap_or(false)
        })
        .collect();
    let rank = |p: &PathBuf| {
        let n = p.file_name().unwrap().to_string_lossy().to_lowercase();
        let size = ["large", "medium", "small", "base", "tiny"].iter().position(|s| n.contains(s)).unwrap_or(9);
        // small is the sweet spot on a laptop CPU; large/medium are very slow
        let pref = [3, 2, 0, 1, 4, 9, 9, 9, 9, 9][size];
        (pref, n.contains(".en"))
    };
    found.sort_by_key(rank);
    found.into_iter().next()
}

pub fn setup() -> VoiceSetup {
    let dirs = whisper_dirs();
    for d in &dirs {
        if let (Some(cli), Some(model)) = (find_cli(d), find_model(d)) {
            return VoiceSetup {
                ready: true,
                folder: d.display().to_string(),
                message: format!("Using {} (local, offline).", model.file_name().unwrap_or_default().to_string_lossy()),
                cli: Some(cli.display().to_string()),
                model: Some(model.display().to_string()),
            };
        }
    }
    let folder = dirs.first().map(|d| d.display().to_string()).unwrap_or_else(|| "whisper".into());
    let main = dirs.iter().find(|d| d.is_dir()).cloned();
    let message = match main {
        Some(d) if find_cli(&d).is_none() => format!("Voice is not set up: whisper-cli.exe is missing in {}. Unzip whisper.cpp's whisper-bin-x64.zip there (all files from its Release folder).", d.display()),
        Some(d) => format!("Voice is not set up: no ggml-*.bin model in {}. Download ggml-small.bin (or ggml-base.bin) from huggingface.co/ggerganov/whisper.cpp into that folder.", d.display()),
        None => format!("Voice is not set up: create the folder {} with whisper-cli.exe (from whisper.cpp's whisper-bin-x64.zip) and a model such as ggml-small.bin.", folder),
    };
    VoiceSetup { ready: false, folder, cli: None, model: None, message }
}

/// Strips whisper's non-speech tags and joins the lines.
pub fn clean_transcript(stdout: &str) -> String {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let mut l = line.trim().to_string();
        // a timestamp prefix like "[00:00:00.000 --> 00:00:02.000]" (if -nt was ignored)
        if l.starts_with('[') && l.contains("-->") {
            if let Some(end) = l.find(']') {
                l = l[end + 1..].trim().to_string();
            }
        }
        for tag in ["[BLANK_AUDIO]", "[MUSIC]", "[Music]", "(music)", "[NOISE]", "(silence)", "[SILENCE]", "[ Silence ]", "[inaudible]", "(inaudible)"] {
            l = l.replace(tag, "");
        }
        let l = l.trim();
        if !l.is_empty() {
            out.push(l.to_string());
        }
    }
    out.join(" ").split_whitespace().collect::<Vec<_>>().join(" ")
}

#[derive(Serialize, Debug, Clone)]
pub struct Transcript {
    pub text: String,
    pub audio_seconds: f64,
    pub took_seconds: f64,
    pub model: String,
    pub language: String,
    pub translated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

pub(crate) fn language_arg(language: Option<&str>) -> Result<String, String> {
    let l = language.unwrap_or("auto").trim().to_lowercase();
    let code = match l.as_str() {
        "" | "auto" => "auto",
        "english" | "en" => "en",
        "urdu" | "ur" | "roman urdu" => "ur",
        "hindi" | "hi" => "hi",
        "arabic" | "ar" => "ar",
        "punjabi" | "pa" => "pa",
        c if c.len() == 2 && c.chars().all(|ch| ch.is_ascii_lowercase()) => c,
        other => return Err(format!("Unknown language '{}'. Use auto, en, ur or another 2-letter code.", other)),
    };
    Ok(code.to_string())
}

/// Runs whisper-cli on a WAV file (any format read_wav understands).
/// `dictation` = a spoken goal from the mic button: the audio is cleaned up
/// and whisper gets the app's vocabulary as context. Files (transcribe_audio)
/// are transcribed as they are.
pub fn transcribe_wav_bytes(bytes: &[u8], language: Option<&str>, translate: bool, dictation: bool) -> Result<Transcript, String> {
    let s = setup();
    if !s.ready {
        return Err(s.message);
    }
    let lang = language_arg(language)?;
    let pcm = read_wav(bytes)?;
    let samples = to_16k(&pcm);
    let quiet = peak(&samples) < 0.01;
    let samples = if dictation && !quiet { clean_audio(&samples) } else { samples };
    let audio_seconds = samples.len() as f64 / 16_000.0;
    if audio_seconds > MAX_AUDIO_SECS {
        return Err("The audio is longer than 60 minutes; split it first.".into());
    }
    if audio_seconds < 0.3 || quiet {
        return Ok(Transcript {
            text: String::new(),
            audio_seconds,
            took_seconds: 0.0,
            model: String::new(),
            language: lang,
            translated: translate,
            note: Some("Nothing was heard — the recording is silent. Check that the right microphone is the Windows default and that 'Let desktop apps access your microphone' is on.".into()),
        });
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("aicw-voice-{}-{}.wav", std::process::id(), n));
    std::fs::write(&tmp, write_wav_16k(&samples)).map_err(|e| format!("Could not write a temporary file: {}", e))?;
    let result = run_whisper(&s, &tmp, &lang, translate, audio_seconds, dictation);
    let _ = std::fs::remove_file(&tmp); // the audio never stays on disk
    result
}

fn run_whisper(s: &VoiceSetup, wav: &Path, lang: &str, translate: bool, audio_seconds: f64, dictation: bool) -> Result<Transcript, String> {
    let model = model_for(s, lang, translate);
    let english_only = model.to_lowercase().contains(".en");
    let started = Instant::now();
    let prompt = if dictation && lang != "ur" { Some(DICTATION_PROMPT) } else { None };
    let fast = if dictation { Some(audio_seconds) } else { None };
    let stdout = run_whisper_raw(s, wav, lang, translate, false, prompt, fast, WHISPER_TIMEOUT_SECS)?;
    let mut text = clean_transcript(&stdout);
    let mut note = None;
    if text.chars().count() > MAX_TEXT_CHARS {
        text = text.chars().take(MAX_TEXT_CHARS).collect();
        note = Some("The transcript was cut at 40,000 characters.".into());
    }
    if text.is_empty() {
        note = Some("No words were recognised (it may have been noise, or a language the model doesn't know).".into());
    }
    Ok(Transcript {
        text,
        audio_seconds: (audio_seconds * 10.0).round() / 10.0,
        took_seconds: (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        model: Path::new(&model).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
        language: lang.to_string(),
        translated: translate && !english_only,
        note,
    })
}

/// Runs whisper-cli and returns its stdout. `timestamps` = keep the
/// "[00:00:01.000 --> 00:00:04.000]" prefix on every line (video timelines);
/// without it whisper prints plain text (-nt). Shared with tools/video.rs.
/// The model to use: when the user speaks English (and no translation), an
/// English-only model of the same size next to the chosen one is more
/// accurate (ggml-small.bin -> ggml-small.en.bin), so it is used if present.
pub(crate) fn model_for(s: &VoiceSetup, lang: &str, translate: bool) -> String {
    let model = s.model.clone().unwrap_or_default();
    if lang == "en" && !translate && !model.to_lowercase().contains(".en") {
        let p = Path::new(&model);
        if let (Some(dir), Some(stem)) = (p.parent(), p.file_stem()) {
            let en = dir.join(format!("{}.en.bin", stem.to_string_lossy()));
            if en.is_file() && en.metadata().map(|m| m.len() > 1000).unwrap_or(false) {
                return en.display().to_string();
            }
        }
    }
    model
}

/// Whisper's encoder always works on a 30-second window, so a 4-second voice
/// command costs as much as 30 seconds of audio. For a short spoken goal the
/// window is shrunk to fit the clip (audio context, 50 frames per second, at
/// least ~8 s so accuracy holds). Files and videos keep the full window.
pub(crate) fn audio_ctx_for(seconds: f64) -> Option<u32> {
    if seconds <= 0.0 || seconds > 28.0 {
        return None;
    }
    let frames = ((seconds + 1.0) * 50.0).ceil() as u32;
    Some(frames.max(400).div_ceil(64) * 64).filter(|f| *f < 1500)
}

/// Threads: whisper is slower on hyper-threads, so use the physical-core
/// count (about half the logical processors), 2 to 8.
fn whisper_threads() -> String {
    std::thread::available_parallelism().map(|n| (n.get() / 2).clamp(2, 8)).unwrap_or(4).to_string()
}

/// `fast` = length of a short spoken goal: smaller audio window + greedy
/// decoding (one guess instead of 5 beams). Several times faster on a CPU.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_whisper_raw(s: &VoiceSetup, wav: &Path, lang: &str, translate: bool, timestamps: bool, prompt: Option<&str>, fast: Option<f64>, timeout_secs: u64) -> Result<String, String> {
    let (cli, model) = (s.cli.clone().unwrap_or_default(), model_for(s, lang, translate));
    let threads = whisper_threads();
    let english_only = model.to_lowercase().contains(".en");
    let mut cmd = Command::new(&cli);
    cmd.arg("-m").arg(&model).arg("-f").arg(wav).arg("-l").arg(if english_only { "en" } else { lang });
    if !timestamps {
        cmd.arg("-nt");
    }
    cmd.args(["-np", "-t", &threads]);
    if translate && !english_only {
        cmd.arg("-tr");
    }
    if let Some(p) = prompt {
        cmd.arg("--prompt").arg(p);
    }
    if let Some(secs) = fast {
        cmd.args(["-bs", "1", "-bo", "1"]);
        if let Some(ctx) = audio_ctx_for(secs) {
            cmd.arg("-ac").arg(ctx.to_string());
        }
    }
    if let Some(dir) = Path::new(&cli).parent() {
        cmd.current_dir(dir); // its DLLs (whisper.dll, ggml*.dll) sit next to it
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd.stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| format!("Could not start whisper-cli ({}): {}", cli, e))?;
    // read the pipes on threads so a chatty process can't block on a full pipe
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let t_out = std::thread::spawn(move || { let mut s = String::new(); let _ = std::io::Read::read_to_string(&mut so, &mut s); s });
    let t_err = std::thread::spawn(move || { let mut s = String::new(); let _ = std::io::Read::read_to_string(&mut se, &mut s); s });
    let status = loop {
        if let Some(st) = child.try_wait().map_err(|e| e.to_string())? {
            break st;
        }
        if started.elapsed() > Duration::from_secs(timeout_secs) {
            let _ = child.kill();
            return Err(format!("Transcription took longer than {} minutes and was stopped (try a smaller model like ggml-base.bin, or a shorter part).", timeout_secs / 60));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let stdout = t_out.join().unwrap_or_default();
    let stderr = t_err.join().unwrap_or_default();
    if !status.success() {
        let last: String = stderr.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(300).collect();
        return Err(format!("whisper-cli failed ({}): {}", status, last));
    }
    Ok(stdout)
}

/// Agent tool: transcribe a .wav file inside the workspace (safe tier).
pub fn transcribe_audio(workspace: &crate::workspace::Workspace, rel: &str, language: Option<&str>, translate: bool) -> Result<Transcript, String> {
    if !rel.to_lowercase().ends_with(".wav") {
        // mp3, m4a, ogg, flac… (and the sound of a video): ffmpeg makes a WAV first
        let bytes = crate::tools::video::audio_wav_bytes(workspace, rel)?;
        return transcribe_wav_bytes(&bytes, language, translate, false);
    }
    let path = workspace.resolve(rel)?;
    let meta = std::fs::metadata(&path).map_err(|_| format!("'{}' does not exist.", rel))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("That audio file is larger than 300 MB.".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Could not read '{}': {}", rel, e))?;
    transcribe_wav_bytes(&bytes, language, translate, false)
}

// ---------------------------------------------------------------
// microphone recording (Windows MCI)
// ---------------------------------------------------------------

#[cfg(windows)]
mod mci {
    #[link(name = "winmm")]
    extern "system" {
        fn mciSendStringW(command: *const u16, ret: *mut u16, ret_len: u32, hwnd: *mut std::ffi::c_void) -> u32;
        fn mciGetErrorStringW(err: u32, text: *mut u16, len: u32) -> i32;
    }

    pub fn send(cmd: &str) -> Result<String, String> {
        let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
        let mut buf = [0u16; 512];
        let rc = unsafe { mciSendStringW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32, std::ptr::null_mut()) };
        if rc == 0 {
            let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
            Ok(String::from_utf16_lossy(&buf[..n]))
        } else {
            let mut e = [0u16; 256];
            unsafe { mciGetErrorStringW(rc, e.as_mut_ptr(), e.len() as u32) };
            let n = e.iter().position(|&c| c == 0).unwrap_or(0);
            Err(format!("{} (MCI error {})", String::from_utf16_lossy(&e[..n]), rc))
        }
    }
}

use std::sync::mpsc::{Receiver, Sender};
#[cfg(windows)]
use std::sync::mpsc::channel;
use std::sync::Mutex;

struct Recording {
    stop: Sender<()>,
    done: Receiver<Result<PathBuf, String>>,
    started: Instant,
}

static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

#[derive(Serialize, Debug)]
pub struct RecordingState {
    pub recording: bool,
    pub seconds: f64,
    pub max_seconds: u64,
}

/// Starts recording from the default microphone (stops by itself after 2 minutes).
pub fn start_recording() -> Result<RecordingState, String> {
    #[allow(unused_mut)]
    let mut slot = RECORDING.lock().map_err(|_| "recorder busy".to_string())?;
    if slot.is_some() {
        return Err("Already recording.".into());
    }
    let s = setup();
    if !s.ready {
        return Err(s.message);
    }
    #[cfg(not(windows))]
    {
        return Err("Recording from the microphone only works on Windows.".into());
    }
    #[cfg(windows)]
    {
        let (stop_tx, stop_rx) = channel::<()>();
        let (done_tx, done_rx) = channel::<Result<PathBuf, String>>();
        let (ready_tx, ready_rx) = channel::<Result<(), String>>();
        let path = std::env::temp_dir().join(format!("aicw-mic-{}.wav", std::process::id()));
        std::thread::Builder::new()
            .name("voice-recorder".into())
            .spawn(move || {
                let _ = mci::send("close aicwrec");
                let opened = mci::send("open new type waveaudio alias aicwrec").and_then(|_| {
                    // ask for 16 kHz mono 16-bit; if the driver refuses, its default is converted later
                    let _ = mci::send("set aicwrec time format ms bitspersample 16 channels 1 samplespersec 16000 bytespersec 32000 alignment 2");
                    mci::send("record aicwrec")
                });
                if let Err(e) = opened {
                    let _ = mci::send("close aicwrec");
                    let _ = ready_tx.send(Err(format!("Could not start the microphone: {}. Check Settings > Privacy > Microphone ('Let desktop apps access your microphone').", e)));
                    return;
                }
                let _ = ready_tx.send(Ok(()));
                let _ = stop_rx.recv_timeout(Duration::from_secs(MAX_RECORD_SECS));
                let _ = mci::send("stop aicwrec");
                let saved = mci::send(&format!("save aicwrec \"{}\"", path.display()));
                let _ = mci::send("close aicwrec");
                let _ = done_tx.send(saved.map(|_| path));
            })
            .map_err(|e| e.to_string())?;
        ready_rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "The microphone didn't start.".to_string())??;
        *slot = Some(Recording { stop: stop_tx, done: done_rx, started: Instant::now() });
        Ok(RecordingState { recording: true, seconds: 0.0, max_seconds: MAX_RECORD_SECS })
    }
}

pub fn recording_state() -> RecordingState {
    let slot = RECORDING.lock().ok();
    let secs = slot.as_ref().and_then(|s| s.as_ref()).map(|r| r.started.elapsed().as_secs_f64());
    RecordingState { recording: secs.is_some(), seconds: secs.unwrap_or(0.0), max_seconds: MAX_RECORD_SECS }
}

/// Stops recording and transcribes it. The recording is deleted afterwards.
pub fn stop_and_transcribe(language: Option<&str>, translate: bool) -> Result<Transcript, String> {
    let rec = RECORDING.lock().map_err(|_| "recorder busy".to_string())?.take().ok_or("Not recording.")?;
    let _ = rec.stop.send(());
    let path = rec.done.recv_timeout(Duration::from_secs(20)).map_err(|_| "The recording could not be saved.".to_string())??;
    let bytes = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    transcribe_wav_bytes(&bytes.map_err(|e| format!("Could not read the recording: {}", e))?, language, translate, true)
}

/// Stops recording and throws it away.
pub fn cancel_recording() {
    if let Some(rec) = RECORDING.lock().ok().and_then(|mut s| s.take()) {
        let _ = rec.stop.send(());
        if let Ok(Ok(p)) = rec.done.recv_timeout(Duration::from_secs(20)) {
            let _ = std::fs::remove_file(p);
        }
    }
}

// ---------------------------------------------------------------
// Tests: `cargo test voice`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn wav(tag: u16, channels: u16, rate: u32, bits: u16, data: &[u8]) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(b"RIFF");
        o.extend_from_slice(&(36 + data.len() as u32 + 10).to_le_bytes());
        o.extend_from_slice(b"WAVE");
        o.extend_from_slice(b"LIST"); // an extra chunk before fmt, as some recorders write
        o.extend_from_slice(&2u32.to_le_bytes());
        o.extend_from_slice(b"ab");
        o.extend_from_slice(b"fmt ");
        o.extend_from_slice(&16u32.to_le_bytes());
        o.extend_from_slice(&tag.to_le_bytes());
        o.extend_from_slice(&channels.to_le_bytes());
        o.extend_from_slice(&rate.to_le_bytes());
        o.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        o.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        o.extend_from_slice(&bits.to_le_bytes());
        o.extend_from_slice(b"data");
        o.extend_from_slice(&(data.len() as u32).to_le_bytes());
        o.extend_from_slice(data);
        o
    }

    #[test]
    fn voice_wav_formats_are_read_and_converted() {
        // 44.1 kHz stereo 16-bit: left +half, right -half -> mono 0; then a loud frame
        let mut d = Vec::new();
        for _ in 0..44_100 {
            d.extend_from_slice(&16384i16.to_le_bytes());
            d.extend_from_slice(&(-16384i16).to_le_bytes());
        }
        let p = read_wav(&wav(1, 2, 44_100, 16, &d)).unwrap();
        assert_eq!((p.rate, p.samples.len()), (44_100, 44_100));
        assert!(p.samples.iter().all(|s| s.abs() < 1e-6), "stereo is mixed to mono");
        assert_eq!(to_16k(&p).len(), 16_000, "one second stays one second");
        // 8-bit unsigned and 32-bit float
        assert_eq!(read_wav(&wav(1, 1, 8_000, 8, &[255, 128, 0])).unwrap().samples, vec![127.0 / 128.0, 0.0, -1.0]);
        let f: Vec<u8> = [0.5f32, -0.25].iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(read_wav(&wav(3, 1, 16_000, 32, &f)).unwrap().samples, vec![0.5, -0.25]);
        // round trip through our own 16 kHz writer
        let back = read_wav(&write_wav_16k(&[0.0, 0.5, -0.5, 1.0])).unwrap();
        assert_eq!(back.rate, 16_000);
        assert!((back.samples[1] - 0.5).abs() < 1e-3 && (back.samples[3] - 1.0).abs() < 1e-3);
        // refused
        assert!(read_wav(b"ID3\x03 mp3 data here").unwrap_err().contains("only .wav"));
        assert!(read_wav(&wav(2, 1, 16_000, 4, &[0; 10])).unwrap_err().contains("isn't supported"));
    }

    #[test]
    fn voice_transcripts_are_cleaned_and_languages_checked() {
        let raw = "\n [BLANK_AUDIO]\n Rename all the photos\n [00:00:02.000 --> 00:00:04.000]   by date taken. \n(music)\n";
        assert_eq!(clean_transcript(raw), "Rename all the photos by date taken.");
        assert_eq!(clean_transcript("[BLANK_AUDIO]\n"), "");
        assert_eq!(language_arg(Some("Urdu")).unwrap(), "ur");
        assert_eq!(language_arg(None).unwrap(), "auto");
        assert!(language_arg(Some("klingon")).is_err());
    }

    /// whisper-cli is replaced by a tiny script that echoes its arguments, so
    /// the whole path (setup search, conversion, arguments, cleanup) is tested.
    #[cfg(unix)]
    #[test]
    fn voice_whisper_is_called_with_the_right_arguments_and_audio_is_deleted() {
        use std::os::unix::fs::PermissionsExt;
        let _guard = TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aicw_whisper_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("whisper-cli");
        std::fs::write(&cli, "#!/bin/sh\necho \"[BLANK_AUDIO]\"\necho \" args: $*\"\nfor a in \"$@\"; do case \"$a\" in *.wav) test -f \"$a\" && echo ' wav-exists';; esac; done\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(dir.join("ggml-base.bin"), vec![0u8; 2000]).unwrap();
        std::fs::write(dir.join("ggml-small.bin"), vec![0u8; 2000]).unwrap();
        std::env::set_var("AICOWORKER_WHISPER_DIR", &dir);
        assert!(setup().ready && setup().model.unwrap().ends_with("ggml-small.bin"), "small is preferred");
        // one second of a 440 Hz tone at 48 kHz
        let d: Vec<u8> = (0..48_000).flat_map(|i| (((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 12_000.0) as i16).to_le_bytes()).collect();
        let t = transcribe_wav_bytes(&wav(1, 1, 48_000, 16, &d), Some("ur"), true, false).unwrap();
        assert!(t.text.contains("-l ur") && t.text.contains("-tr") && t.text.contains("-nt") && t.text.contains("ggml-small.bin") && t.text.contains("wav-exists"), "{}", t.text);
        assert_eq!((t.audio_seconds, t.translated), (1.0, true));
        assert!(!t.text.contains("--prompt"), "files get no prompt: {}", t.text);
        // a spoken English goal: the English-only model of the same size, and the app's words as context
        std::fs::write(dir.join("ggml-small.en.bin"), vec![0u8; 2000]).unwrap();
        let g = transcribe_wav_bytes(&wav(1, 1, 48_000, 16, &d), Some("en"), false, true).unwrap();
        assert!(g.text.contains("ggml-small.en.bin") && g.text.contains("--prompt AI CoWorker") && g.text.contains("-l en"), "{}", g.text);
        assert!(g.text.contains("-bs 1 -bo 1 -ac 448"), "short goal = greedy + small audio window: {}", g.text);
        assert!(!t.text.contains("-ac ") && !t.text.contains("-bs 1"), "files keep full accuracy: {}", t.text);
        assert!(g.audio_seconds > 1.7 && g.audio_seconds < 1.9, "0.4 s of silence added at both ends: {}", g.audio_seconds);
        // Urdu: multilingual model, no English prompt
        let u = transcribe_wav_bytes(&wav(1, 1, 48_000, 16, &d), Some("ur"), false, true).unwrap();
        assert!(u.text.contains("ggml-small.bin") && !u.text.contains("--prompt"), "{}", u.text);
        let leftovers: Vec<_> = std::fs::read_dir(std::env::temp_dir()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with(&format!("aicw-voice-{}-", std::process::id()))).collect();
        assert!(leftovers.is_empty(), "the temporary audio is deleted");
        // silence never reaches whisper
        let silent = transcribe_wav_bytes(&wav(1, 1, 16_000, 16, &vec![0u8; 32_000]), None, false, true).unwrap();
        assert!(silent.text.is_empty() && silent.note.unwrap().contains("silent"));
        // not set up
        std::fs::remove_file(&cli).unwrap();
        std::env::set_var("AICOWORKER_WHISPER_DIR", dir.join("nope"));
        assert!(!setup().ready);
        std::env::remove_var("AICOWORKER_WHISPER_DIR");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn voice_short_goals_get_a_small_audio_window() {
        assert_eq!(audio_ctx_for(4.4), Some(448), "at least ~8 s, rounded up to 64");
        assert_eq!(audio_ctx_for(12.0), Some(704));
        assert_eq!(audio_ctx_for(29.0), None, "long clips keep the full 30 s window");
        assert_eq!(audio_ctx_for(0.0), None);
        let t: usize = whisper_threads().parse().unwrap();
        assert!((2..=8).contains(&t));
    }

    #[test]
    fn voice_mic_audio_is_trimmed_boosted_and_padded() {
        // 1 s silence (with a DC offset), 1 s quiet speech-like tone, 2 s silence
        let mut x = vec![0.02f32; 16_000];
        x.extend((0..16_000).map(|i| 0.02 + 0.05 * (i as f32 * 300.0 * std::f32::consts::TAU / 16_000.0).sin()));
        x.extend(vec![0.02f32; 32_000]);
        let y = clean_audio(&x);
        let secs = y.len() as f32 / 16_000.0;
        assert!(secs > 2.3 && secs < 2.5, "1 s of speech + 0.3 s margins + 0.4 s pads on each side, got {} s", secs);
        let p = peak(&y);
        assert!((p - 0.9).abs() < 0.02, "boosted to 90%: {}", p);
        assert!(y[..6_400].iter().all(|v| *v == 0.0), "padding is silent");
        let mean = y.iter().sum::<f32>() / y.len() as f32;
        assert!(mean.abs() < 0.01, "DC offset removed");
        assert!(clean_audio(&[]).is_empty());
    }
}

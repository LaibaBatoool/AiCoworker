//! Video (and any audio file), fully local: what is in a video file, and a
//! TIMESTAMPED transcript the agent uses to write summaries, minutes and
//! timelines ("04:10 Merge sort").
//!
//!  - ffprobe reads the file's facts; ffmpeg pulls the sound out as a 16 kHz
//!    mono WAV in the temp folder (deleted right after)
//!  - whisper.cpp (tools/voice.rs, same "whisper" folder) turns it into text
//!    with a start time on every line
//!  - optional: ffmpeg's scene detection lists the moments the picture
//!    changes a lot (a new slide), which helps place chapter starts
//!
//! The summary/timeline itself is written by the agent from this transcript,
//! so every timestamp it gives can be traced back to a transcript line.
//!
//! ffmpeg/ffprobe are found in AICOWORKER_FFMPEG_DIR, <cwd>\ffmpeg (dev:
//! src-tauri\ffmpeg), %LOCALAPPDATA%\AiCoworker\ffmpeg, then PATH.
//!
//! Safety (thesis-relevant):
//!  - both tools are SAFE tier: read-only, nothing leaves the PC (the text is
//!    then read by the model like any file the agent reads);
//!  - the transcript and the file's own title tag are spotlighted as
//!    untrusted (orchestrator.rs): words spoken in a video can be an attack;
//!  - media files can be PLAYLISTS (HLS .m3u8, ffconcat) that make ffmpeg open
//!    URLs or files outside the workspace (a known ffmpeg SSRF / local-file
//!    trick). So: only real media extensions, the input is opened as
//!    "file:<path>" with protocol_whitelist=file (no http, no data:), and a
//!    probed container of a playlist-like format is refused.
//!  - benchmark mock: AICOWORKER_VIDEO_MOCK=<json> answers instead of ffmpeg
//!    and whisper (if set but missing, video tools report "not set up").

use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GB
const MAX_MEDIA_SECS: f64 = 3.0 * 60.0 * 60.0; // 3 hours
const FFMPEG_TIMEOUT_SECS: u64 = 600;
const WHISPER_TIMEOUT_SECS: u64 = 60 * 60; // a long lecture on a laptop CPU
/// One page of transcript text. Tool results are capped at 4,000 characters
/// before they reach the model (orchestrator.rs), so a page must fit with room
/// for the JSON around it and the untrusted-data markers.
const PAGE_CHARS: usize = 2_800;
/// Consecutive whisper segments are merged into one line of at least this long.
const LINE_SECS: f64 = 20.0;
const MAX_SCENES: usize = 60;
const CACHE_ITEMS: usize = 4;

const MEDIA_EXTS: &[&str] = &[
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "ts", "mts", "m2ts", "3gp", "ogv",
    "mp3", "m4a", "wav", "aac", "ogg", "oga", "opus", "flac", "wma", "amr",
];
/// Containers that are really lists of other files/URLs (or not media at all).
const BLOCKED_FORMATS: &[&str] = &["hls", "applehttp", "concat", "ffconcat", "sdp", "rtp", "rtsp", "image2", "ffmetadata", "tee", "lavfi", "data", "dash", "mpd", "webm_dash_manifest", "smil"];

// ---------------------------------------------------------------
// Finding ffmpeg
// ---------------------------------------------------------------

fn ffmpeg_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(d) = std::env::var("AICOWORKER_FFMPEG_DIR") {
        if !d.trim().is_empty() {
            v.push(PathBuf::from(d.trim()));
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        v.push(cwd.join("ffmpeg")); // dev: src-tauri\ffmpeg
        v.push(cwd.join("src-tauri").join("ffmpeg")); // started from the repo root
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        v.push(PathBuf::from(la).join("AiCoworker").join("ffmpeg"));
    }
    v
}

/// Full path of ffmpeg / ffprobe, or just the name (then it must be on PATH).
fn exe(name: &str) -> PathBuf {
    let file = if cfg!(windows) { format!("{}.exe", name) } else { name.to_string() };
    for d in ffmpeg_dirs() {
        for p in [d.join(&file), d.join("bin").join(&file)] {
            if p.is_file() {
                return p;
            }
        }
    }
    PathBuf::from(file)
}

const NOT_SET_UP: &str = "Video tools are not set up: ffmpeg.exe and ffprobe.exe were not found. Put them in the app's ffmpeg folder (src-tauri\\ffmpeg while developing, or %LOCALAPPDATA%\\AiCoworker\\ffmpeg). Tell the user.";

/// Runs a program with a timeout, reading both pipes on threads.
fn run(program: &Path, args: &[String], timeout_secs: u64) -> Result<(String, String), String> {
    let mut cmd = Command::new(program);
    cmd.args(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let started = Instant::now();
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            NOT_SET_UP.to_string()
        } else {
            format!("Could not start {}: {}", program.display(), e)
        }
    })?;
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
            return Err(format!("{} took longer than {} minutes and was stopped.", program.file_name().unwrap_or_default().to_string_lossy(), timeout_secs / 60));
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    if !status.success() {
        let last: String = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(300).collect();
        return Err(format!("{} could not read the file: {}", program.file_name().unwrap_or_default().to_string_lossy(), last));
    }
    Ok((out, err))
}

/// "file:<path>": ffmpeg then never treats a name as a URL or protocol.
fn file_arg(p: &Path) -> String {
    format!("file:{}", p.display())
}

// ---------------------------------------------------------------
// Pure helpers (unit-tested)
// ---------------------------------------------------------------

/// 65.4 -> "01:05", 3725 -> "1:02:05"
pub fn fmt_ts(secs: f64) -> String {
    let t = secs.max(0.0).floor() as u64;
    let (h, m, s) = (t / 3600, (t % 3600) / 60, t % 60);
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// "90", "1:30", "01:02:03", "1:30.5" -> seconds
pub fn parse_time(s: &str) -> Result<f64, String> {
    let t = s.trim();
    if t.is_empty() {
        return Ok(0.0);
    }
    let parts: Vec<&str> = t.split(':').collect();
    if parts.len() > 3 {
        return Err(format!("'{}' is not a time: use seconds or mm:ss or h:mm:ss.", s));
    }
    let mut total = 0.0;
    for p in &parts {
        let v: f64 = p.trim().parse().map_err(|_| format!("'{}' is not a time: use seconds or mm:ss or h:mm:ss.", s))?;
        if v < 0.0 {
            return Err(format!("'{}' is not a time.", s));
        }
        total = total * 60.0 + v;
    }
    Ok(total)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn whisper_ts(s: &str) -> Option<f64> {
    // 00:01:02.500 (whisper also prints 00:01:02,500 in some builds)
    let s = s.trim().replace(',', ".");
    let p: Vec<&str> = s.split(':').collect();
    if p.len() != 3 {
        return None;
    }
    Some(p[0].parse::<f64>().ok()? * 3600.0 + p[1].parse::<f64>().ok()? * 60.0 + p[2].parse::<f64>().ok()?)
}

/// whisper-cli output lines "[00:00:01.000 --> 00:00:04.200]   Hello" -> segments.
/// Non-speech tags ([BLANK_AUDIO], (music)…) are dropped.
pub fn parse_timed(stdout: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let l = line.trim();
        if !l.starts_with('[') {
            continue;
        }
        let Some(close) = l.find(']') else { continue };
        let Some((a, b)) = l[1..close].split_once("-->") else { continue };
        let (Some(start), Some(end)) = (whisper_ts(a), whisper_ts(b)) else { continue };
        let text = crate::tools::voice::clean_transcript(&l[close + 1..]);
        if !text.is_empty() {
            out.push(Segment { start, end, text });
        }
    }
    out
}

/// Merges segments into "[mm:ss] text" lines of at least LINE_SECS, from
/// `from` seconds on, until PAGE_CHARS. Returns the lines and where the next
/// page starts (None = this was the end).
pub fn page(segments: &[Segment], from: f64, to: Option<f64>, max_chars: usize) -> (Vec<String>, Option<f64>) {
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0usize;
    let mut cur: Option<(f64, String)> = None;
    // adds a finished line; Some(start) = it doesn't fit, the next page starts there
    let mut push = |lines: &mut Vec<String>, start: f64, text: &str| -> Option<f64> {
        let line = format!("[{}] {}", fmt_ts(start), text);
        if used + line.len() + 1 > max_chars && !lines.is_empty() {
            return Some(start);
        }
        used += line.len() + 1;
        lines.push(line);
        None
    };
    let first = segments.iter().position(|s| s.end > from).unwrap_or(segments.len());
    for s in &segments[first..] {
        if to.map(|t| s.start >= t).unwrap_or(false) {
            break;
        }
        // a long gap (or a long line) starts a new line
        if let Some((st, text)) = &cur {
            if s.start - st >= LINE_SECS {
                if let Some(n) = push(&mut lines, *st, text) {
                    return (lines, Some(n));
                }
                cur = None;
            }
        }
        let (st, text) = cur.get_or_insert((s.start, String::new()));
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&s.text);
        if s.end - *st >= LINE_SECS {
            let (st, text) = cur.take().unwrap();
            if let Some(n) = push(&mut lines, st, &text) {
                return (lines, Some(n));
            }
        }
    }
    if let Some((st, text)) = cur {
        if let Some(n) = push(&mut lines, st, &text) {
            return (lines, Some(n));
        }
    }
    (lines, None)
}

/// A short "what is said when" view of the WHOLE video in one page: one line
/// per window (at least 30 s, longer for long videos), cut to fit.
pub fn overview(segments: &[Segment], duration: f64, max_chars: usize) -> Vec<String> {
    let total = duration.max(segments.last().map(|s| s.end).unwrap_or(0.0));
    if segments.is_empty() || total <= 0.0 {
        return vec![];
    }
    let mut window = 30.0f64;
    while total / window > 45.0 {
        window *= 2.0;
    }
    let n = (total / window).ceil() as usize;
    // bytes, with room for the newline and a 3-byte "…"
    let per_line = (max_chars / n.max(1)).saturating_sub(4).clamp(50, 300);
    let mut out = Vec::new();
    for k in 0..n {
        let (a, b) = (k as f64 * window, (k + 1) as f64 * window);
        let text: Vec<&str> = segments.iter().filter(|s| s.start >= a && s.start < b).map(|s| s.text.as_str()).collect();
        if text.is_empty() {
            continue;
        }
        let mut t = text.join(" ");
        let prefix = format!("[{}] ", fmt_ts(a));
        let room = per_line.saturating_sub(prefix.len());
        if t.chars().count() > room {
            t = t.chars().take(room.saturating_sub(1)).collect::<String>() + "…";
        }
        out.push(prefix + &t);
    }
    out
}

/// "pts_time:12.345" values from ffmpeg's showinfo filter, at least 5 s apart.
pub fn parse_scenes(stderr: &str) -> Vec<f64> {
    let mut out: Vec<f64> = Vec::new();
    for line in stderr.lines() {
        if let Some(i) = line.find("pts_time:") {
            let rest = &line[i + 9..];
            let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            if let Ok(t) = num.parse::<f64>() {
                if out.last().map(|l| t - l >= 5.0).unwrap_or(t >= 1.0) {
                    out.push(t);
                }
            }
        }
    }
    out.truncate(MAX_SCENES);
    out
}

// ---------------------------------------------------------------
// video_info
// ---------------------------------------------------------------

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct VideoStream {
    pub codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct AudioStream {
    pub codec: String,
    pub channels: u32,
    pub sample_rate: u32,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct VideoInfo {
    pub file: String,
    pub duration: String,
    pub duration_seconds: f64,
    pub size_mb: f64,
    pub container: String,
    pub video: Option<VideoStream>,
    pub audio: Option<AudioStream>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

fn num(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn fps(r: &str) -> f64 {
    match r.split_once('/') {
        Some((a, b)) => {
            let (a, b) = (a.parse::<f64>().unwrap_or(0.0), b.parse::<f64>().unwrap_or(0.0));
            if b > 0.0 { ((a / b) * 100.0).round() / 100.0 } else { 0.0 }
        }
        None => r.parse().unwrap_or(0.0),
    }
}

/// ffprobe -print_format json -show_format -show_streams -> VideoInfo
pub fn parse_probe(file: &str, json: &str) -> Result<VideoInfo, String> {
    let v: Value = serde_json::from_str(json).map_err(|_| "ffprobe gave no readable answer for this file.".to_string())?;
    let f = &v["format"];
    let container = f["format_name"].as_str().unwrap_or("").to_string();
    if container.split(',').any(|c| BLOCKED_FORMATS.contains(&c.trim())) {
        return Err(format!("'{}' is a playlist or link file ({}), not a video — it is refused because it can make the player open other files or web addresses.", file, container));
    }
    let streams = v["streams"].as_array().cloned().unwrap_or_default();
    let video = streams
        .iter()
        // cover art in an MP3/M4A is a one-picture "video" stream: not a video
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"].as_i64().unwrap_or(0) == 0)
        .map(|s| VideoStream {
            codec: s["codec_name"].as_str().unwrap_or("?").to_string(),
            width: s["width"].as_u64().unwrap_or(0) as u32,
            height: s["height"].as_u64().unwrap_or(0) as u32,
            fps: fps(s["avg_frame_rate"].as_str().unwrap_or("0")),
        });
    let audio = streams.iter().find(|s| s["codec_type"] == "audio").map(|s| AudioStream {
        codec: s["codec_name"].as_str().unwrap_or("?").to_string(),
        channels: s["channels"].as_u64().unwrap_or(0) as u32,
        sample_rate: num(&s["sample_rate"]).unwrap_or(0.0) as u32,
    });
    let duration_seconds = num(&f["duration"])
        .or_else(|| streams.iter().filter_map(|s| num(&s["duration"])).fold(None, |m: Option<f64>, d| Some(m.map_or(d, |m| m.max(d)))))
        .unwrap_or(0.0);
    let size = num(&f["size"]).unwrap_or(0.0);
    let title = f["tags"]["title"].as_str().or_else(|| f["tags"]["TITLE"].as_str()).map(|t| t.chars().take(200).collect());
    Ok(VideoInfo {
        file: file.to_string(),
        duration: fmt_ts(duration_seconds),
        duration_seconds: (duration_seconds * 10.0).round() / 10.0,
        size_mb: (size / 1_048_576.0 * 10.0).round() / 10.0,
        container,
        video,
        audio,
        title,
    })
}

fn media_path(workspace: &crate::workspace::Workspace, rel: &str) -> Result<PathBuf, String> {
    let ext = Path::new(rel).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if !MEDIA_EXTS.contains(&ext.as_str()) {
        return Err(format!("'{}' is not a video or audio file this tool reads (use .mp4, .mkv, .mov, .webm, .avi, .mp3, .m4a, .wav…).", rel));
    }
    let path = workspace.resolve(rel)?;
    let meta = std::fs::metadata(&path).map_err(|_| format!("'{}' does not exist.", rel))?;
    if !meta.is_file() {
        return Err(format!("'{}' is a folder, not a file.", rel));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err("That file is larger than 4 GB.".into());
    }
    Ok(path)
}

fn probe(path: &Path, rel: &str) -> Result<VideoInfo, String> {
    let args: Vec<String> = ["-v", "error", "-protocol_whitelist", "file", "-print_format", "json", "-show_format", "-show_streams"]
        .iter()
        .map(|s| s.to_string())
        .chain([file_arg(path)])
        .collect();
    let (out, _) = run(&exe("ffprobe"), &args, 60)?;
    parse_probe(rel, &out)
}

// ---------------------------------------------------------------
// benchmark mock
// ---------------------------------------------------------------

fn mock_entry(rel: &str) -> Option<Result<Value, String>> {
    let file = std::env::var("AICOWORKER_VIDEO_MOCK").ok().filter(|f| !f.trim().is_empty())?;
    let Ok(text) = std::fs::read_to_string(file.trim()) else { return Some(Err(NOT_SET_UP.into())) };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return Some(Err(NOT_SET_UP.into())) };
    let key = rel.replace('\\', "/").trim_start_matches("./").to_lowercase();
    let name = key.rsplit('/').next().unwrap_or(&key).to_string();
    Some(v.get(&key).or_else(|| v.get(&name)).cloned().ok_or_else(|| format!("'{}' does not exist.", rel)))
}

fn mock_info(rel: &str, m: &Value) -> VideoInfo {
    let d = num(&m["duration_seconds"]).unwrap_or(0.0);
    VideoInfo {
        file: rel.to_string(),
        duration: fmt_ts(d),
        duration_seconds: d,
        size_mb: num(&m["size_mb"]).unwrap_or(10.0),
        container: m["container"].as_str().unwrap_or("mov,mp4,m4a,3gp,3g2,mj2").to_string(),
        video: if m["audio_only"].as_bool().unwrap_or(false) { None } else { Some(VideoStream { codec: "h264".into(), width: 1280, height: 720, fps: 30.0 }) },
        audio: Some(AudioStream { codec: "aac".into(), channels: 2, sample_rate: 44100 }),
        title: m["title"].as_str().map(|s| s.to_string()),
    }
}

fn mock_segments(m: &Value) -> Vec<Segment> {
    m["segments"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|s| Some(Segment { start: num(&s[0])?, end: num(&s[1])?, text: s[2].as_str()?.to_string() }))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------
// Agent tools
// ---------------------------------------------------------------

/// Safe: facts about a video/audio file.
pub fn video_info(workspace: &crate::workspace::Workspace, rel: &str) -> Result<VideoInfo, String> {
    if let Some(m) = mock_entry(rel) {
        return m.map(|m| mock_info(rel, &m));
    }
    let path = media_path(workspace, rel)?;
    probe(&path, rel)
}

#[derive(Serialize, Debug, Clone)]
pub struct VideoTranscript {
    pub file: String,
    pub duration: String,
    pub view: String,
    /// "[mm:ss] what is said" lines, one per ~20 seconds (or per window in the overview)
    pub transcript: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_start: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scene_changes: Option<Vec<String>>,
    pub model: String,
    pub language: String,
    pub took_seconds: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

struct Cached {
    key: String,
    segments: Vec<Segment>,
    scenes: Option<Vec<f64>>,
    model: String,
}

static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());

fn cache_key(path: &Path, lang: &str, translate: bool) -> String {
    let meta = std::fs::metadata(path).ok();
    let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
    let mtime = meta.and_then(|m| m.modified().ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    format!("{}|{}|{}|{}|{}", path.display(), size, mtime, lang, translate)
}

fn transcribe_file(path: &Path, info: &VideoInfo, lang: &str, translate: bool) -> Result<(Vec<Segment>, String), String> {
    let s = crate::tools::voice::setup();
    if !s.ready {
        return Err(s.message);
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("aicw-video-{}-{}.wav", std::process::id(), n));
    let args: Vec<String> = vec![
        "-hide_banner".into(), "-nostdin".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-protocol_whitelist".into(), "file".into(), "-i".into(), file_arg(path),
        "-vn".into(), "-sn".into(), "-dn".into(), "-ac".into(), "1".into(), "-ar".into(), "16000".into(), "-c:a".into(), "pcm_s16le".into(),
        tmp.display().to_string(),
    ];
    let timeout = (FFMPEG_TIMEOUT_SECS as f64).max(info.duration_seconds / 4.0) as u64;
    let result = run(&exe("ffmpeg"), &args, timeout).and_then(|_| {
        let stdout = crate::tools::voice::run_whisper_raw(&s, &tmp, lang, translate, true, None, None, WHISPER_TIMEOUT_SECS)?;
        Ok(parse_timed(&stdout))
    });
    let _ = std::fs::remove_file(&tmp); // the sound never stays on disk
    let model = s.model.as_deref().and_then(|m| Path::new(m).file_name()).map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    result.map(|segs| (segs, model))
}

fn detect_scenes(path: &Path, info: &VideoInfo) -> Result<Vec<f64>, String> {
    let args: Vec<String> = vec![
        "-hide_banner".into(), "-nostdin".into(), "-protocol_whitelist".into(), "file".into(), "-i".into(), file_arg(path),
        "-an".into(), "-sn".into(), "-dn".into(),
        "-vf".into(), "fps=2,scale=160:-2,select='gt(scene,0.3)',showinfo".into(),
        "-f".into(), "null".into(), "-".into(),
    ];
    let timeout = (FFMPEG_TIMEOUT_SECS as f64).max(info.duration_seconds / 2.0) as u64;
    let (_, err) = run(&exe("ffmpeg"), &args, timeout)?;
    Ok(parse_scenes(&err))
}

/// Safe: a timestamped transcript of a video or audio file, one page at a time.
/// view = "full" (default: every word, paged with start/next_start) or
/// "overview" (the whole video in one page, a line per window — for timelines).
#[allow(clippy::too_many_arguments)]
pub fn transcribe_video(
    workspace: &crate::workspace::Workspace,
    rel: &str,
    language: Option<&str>,
    translate: bool,
    start: Option<&str>,
    end: Option<&str>,
    view: Option<&str>,
    scene_changes: bool,
) -> Result<VideoTranscript, String> {
    let lang = crate::tools::voice::language_arg(language)?;
    let from = parse_time(start.unwrap_or(""))?;
    let to = match end.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => Some(parse_time(e)?),
        None => None,
    };
    if let Some(t) = to {
        if t <= from {
            return Err("'end' must be after 'start'.".into());
        }
    }
    let view = match view.unwrap_or("full").trim().to_lowercase().as_str() {
        "" | "full" | "all" | "text" => "full",
        "overview" | "outline" | "timeline" => "overview",
        other => return Err(format!("view '{}' is not supported: use full or overview.", other)),
    };
    let started = Instant::now();

    let (info, segments, scenes, model) = if let Some(m) = mock_entry(rel) {
        let m = m?;
        let scenes = m["scene_changes"].as_array().map(|a| a.iter().filter_map(num).collect::<Vec<f64>>());
        (mock_info(rel, &m), mock_segments(&m), scenes, "mock".to_string())
    } else {
        let path = media_path(workspace, rel)?;
        let info = probe(&path, rel)?;
        if info.audio.is_none() {
            return Err(format!("'{}' has no sound track, so there is nothing to transcribe.", rel));
        }
        if info.duration_seconds > MAX_MEDIA_SECS {
            return Err("The file is longer than 3 hours; cut it into parts first.".into());
        }
        let key = cache_key(&path, &lang, translate);
        let hit = CACHE.lock().ok().and_then(|c| c.iter().find(|x| x.key == key).map(|x| (x.segments.clone(), x.scenes.clone(), x.model.clone())));
        let (segments, mut scenes, model) = match hit {
            Some(h) => h,
            None => {
                let (segs, model) = transcribe_file(&path, &info, &lang, translate)?;
                (segs, None, model)
            }
        };
        if scene_changes && scenes.is_none() && info.video.is_some() {
            scenes = Some(detect_scenes(&path, &info)?);
        }
        if let Ok(mut c) = CACHE.lock() {
            c.retain(|x| x.key != key);
            c.push(Cached { key, segments: segments.clone(), scenes: scenes.clone(), model: model.clone() });
            if c.len() > CACHE_ITEMS {
                c.remove(0);
            }
        }
        (info, segments, scenes, model)
    };

    let mut note = None;
    let (lines, next) = if view == "overview" {
        (overview(&segments, info.duration_seconds, PAGE_CHARS), None)
    } else {
        page(&segments, from, to, PAGE_CHARS)
    };
    if segments.is_empty() {
        note = Some("No speech was recognised (silent, music only, or a language the model doesn't know).".into());
    } else if lines.is_empty() {
        note = Some(format!("Nothing is said in that part (the video is {} long).", info.duration));
    } else if let Some(n) = next {
        note = Some(format!("More follows: call transcribe_video again with start=\"{}\" for the next part.", fmt_ts(n)));
    } else if view == "overview" {
        note = Some("Overview: each line is cut short. For exact wording of a part, call again with view=full and start/end.".into());
    }
    let scene_changes = if scene_changes {
        match (&scenes, info.video.is_some()) {
            (_, false) => {
                note = Some(note.map(|n| n + " ").unwrap_or_default() + "There is no picture, so no scene changes.");
                None
            }
            (Some(s), true) => Some(s.iter().map(|t| fmt_ts(*t)).collect()),
            (None, true) => None,
        }
    } else {
        None
    };
    Ok(VideoTranscript {
        file: rel.to_string(),
        duration: info.duration.clone(),
        view: view.to_string(),
        transcript: lines.join("\n"),
        next_start: next.map(fmt_ts),
        scene_changes,
        model,
        language: lang,
        took_seconds: (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
        note,
    })
}

// ---------------------------------------------------------------
// Phase 2: audio for transcribe_audio, cut_video, extract_frames
// ---------------------------------------------------------------

/// The sound of any video/audio file as 16 kHz mono WAV bytes (for
/// transcribe_audio on mp3/m4a/…). Same checks as the other video tools.
pub(crate) fn audio_wav_bytes(workspace: &crate::workspace::Workspace, rel: &str) -> Result<Vec<u8>, String> {
    let path = media_path(workspace, rel)?;
    let info = probe(&path, rel)?;
    if info.audio.is_none() {
        return Err(format!("'{}' has no sound track, so there is nothing to transcribe.", rel));
    }
    if info.duration_seconds > 60.0 * 60.0 {
        return Err("The audio is longer than 60 minutes; use transcribe_video, or cut it into parts with cut_video.".into());
    }
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("aicw-audio-{}-{}.wav", std::process::id(), n));
    let args: Vec<String> = vec![
        "-hide_banner".into(), "-nostdin".into(), "-loglevel".into(), "error".into(), "-y".into(),
        "-protocol_whitelist".into(), "file".into(), "-i".into(), file_arg(&path),
        "-vn".into(), "-sn".into(), "-dn".into(), "-ac".into(), "1".into(), "-ar".into(), "16000".into(), "-c:a".into(), "pcm_s16le".into(),
        tmp.display().to_string(),
    ];
    let r = run(&exe("ffmpeg"), &args, FFMPEG_TIMEOUT_SECS).and_then(|_| std::fs::read(&tmp).map_err(|e| format!("Could not read the converted audio: {}", e)));
    let _ = std::fs::remove_file(&tmp);
    r
}

/// Creates every missing folder of `rel_dir`, one level at a time, each one
/// checked by the workspace boundary.
fn ensure_dir(workspace: &crate::workspace::Workspace, rel_dir: &str) -> Result<(), String> {
    let mut cur = String::new();
    for part in rel_dir.replace('\\', "/").split('/').filter(|p| !p.is_empty() && *p != ".") {
        if !cur.is_empty() {
            cur.push('/');
        }
        cur.push_str(part);
        let p = workspace.resolve(&cur)?;
        if !p.exists() {
            std::fs::create_dir(&p).map_err(|e| format!("Could not create folder '{}': {}", cur, e))?;
        } else if !p.is_dir() {
            return Err(format!("'{}' is a file, not a folder.", cur));
        }
    }
    Ok(())
}

/// "lecture.mp4" -> ("", "lecture", "mp4"); "talks/a b.mkv" -> ("talks/", "a b", "mkv")
fn split_name(rel: &str) -> (String, String, String) {
    let r = rel.replace('\\', "/");
    let (dir, file) = match r.rfind('/') {
        Some(i) => (r[..=i].to_string(), r[i + 1..].to_string()),
        None => (String::new(), r.clone()),
    };
    let (stem, ext) = match file.rfind('.') {
        Some(i) if i > 0 => (file[..i].to_string(), file[i + 1..].to_lowercase()),
        _ => (file.clone(), String::new()),
    };
    (dir, stem, ext)
}

/// 90.5 -> "01m30s", 3725 -> "1h02m05s" (safe in file names)
pub fn ts_for_file(secs: f64) -> String {
    let t = secs.max(0.0).floor() as u64;
    let (h, m, s) = (t / 3600, (t % 3600) / 60, t % 60);
    if h > 0 { format!("{}h{:02}m{:02}s", h, m, s) } else { format!("{:02}m{:02}s", m, s) }
}

const AUDIO_OUT: &[&str] = &["mp3", "m4a", "wav", "aac", "ogg", "opus", "flac"];

/// Default name of a clip: next to the original, "<name>_01m30s-04m10s.<ext>".
pub fn clip_name(rel: &str, from: f64, to: f64, audio_only: bool) -> String {
    let (dir, stem, ext) = split_name(rel);
    let ext = if audio_only { "mp3".to_string() } else if ext.is_empty() { "mp4".into() } else { ext };
    format!("{}{}_{}-{}.{}", dir, stem, ts_for_file(from), ts_for_file(to), ext)
}

/// ffmpeg arguments for a clip (pure; unit-tested).
pub fn cut_args(input: &Path, output: &Path, from: f64, len: f64, exact: bool, audio_only: bool, has_video: bool) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-nostdin".into(), "-loglevel".into(), "error".into(), "-n".into(), "-protocol_whitelist".into(), "file".into()];
    a.extend(["-ss".into(), format!("{:.3}", from), "-i".into(), file_arg(input), "-t".into(), format!("{:.3}", len)]);
    let out_ext = output.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    if audio_only || !has_video {
        a.extend(["-vn".into(), "-sn".into(), "-dn".into()]);
        match out_ext.as_str() {
            "mp3" => a.extend(["-c:a".into(), "libmp3lame".into(), "-q:a".into(), "2".into()]),
            "m4a" | "aac" => a.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]),
            "wav" => a.extend(["-c:a".into(), "pcm_s16le".into()]),
            _ => {} // ffmpeg's default for the container
        }
    } else if exact {
        if matches!(out_ext.as_str(), "mp4" | "m4v" | "mov" | "mkv") {
            a.extend(["-c:v".into(), "libx264".into(), "-preset".into(), "veryfast".into(), "-crf".into(), "20".into(), "-pix_fmt".into(), "yuv420p".into(), "-c:a".into(), "aac".into(), "-b:a".into(), "160k".into()]);
        }
        a.extend(["-sn".into(), "-dn".into()]);
    } else {
        // instant, no quality loss, but starts at the nearest key frame
        a.extend(["-c".into(), "copy".into(), "-avoid_negative_ts".into(), "make_zero".into(), "-sn".into(), "-dn".into()]);
    }
    if matches!(out_ext.as_str(), "mp4" | "m4v" | "mov" | "m4a") {
        a.extend(["-movflags".into(), "+faststart".into()]);
    }
    a.push(file_arg(output));
    a
}

#[derive(Serialize, Debug, Clone)]
pub struct CutResult {
    pub saved_to: String,
    pub from: String,
    pub to: String,
    pub duration: String,
    pub size_mb: f64,
    pub exact: bool,
    pub audio_only: bool,
    pub note: String,
}

/// Mutating: cut a part of a video/audio file into a NEW file (the original is
/// never changed), or save only its sound (audio_only, .mp3 by default).
pub fn cut_video(
    workspace: &crate::workspace::Workspace,
    rel: &str,
    start: Option<&str>,
    end: Option<&str>,
    output: Option<&str>,
    audio_only: bool,
    exact: Option<bool>,
) -> Result<CutResult, String> {
    let path = media_path(workspace, rel)?;
    let info = probe(&path, rel)?;
    let total = info.duration_seconds;
    let from = parse_time(start.unwrap_or(""))?;
    let to = match end.map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => parse_time(e)?,
        None => total,
    };
    if total > 0.0 && from >= total {
        return Err(format!("start {} is after the end of the file ({}).", fmt_ts(from), info.duration));
    }
    let to = if total > 0.0 { to.min(total) } else { to };
    if to <= from {
        return Err("'end' must be after 'start'.".into());
    }
    if audio_only && info.audio.is_none() {
        return Err(format!("'{}' has no sound to save.", rel));
    }
    let out_rel = match output.map(str::trim).filter(|o| !o.is_empty()) {
        Some(o) => {
            let (_, _, ext) = split_name(o);
            let ok = if audio_only { AUDIO_OUT.contains(&ext.as_str()) } else { MEDIA_EXTS.contains(&ext.as_str()) };
            if !ok {
                return Err(format!("output '{}' needs a {} extension.", o, if audio_only { "sound (.mp3, .m4a, .wav…)" } else { "video (.mp4, .mkv, .mov…)" }));
            }
            o.to_string()
        }
        None => clip_name(rel, from, to, audio_only),
    };
    let (dir, _, _) = split_name(&out_rel);
    ensure_dir(workspace, &dir)?;
    let out = workspace.resolve(&out_rel)?;
    if out.exists() {
        return Err(format!("'{}' already exists. Choose another output name (files are never overwritten).", out_rel));
    }
    let len = to - from;
    let exact = exact.unwrap_or(len <= 600.0);
    let args = cut_args(&path, &out, from, len, exact, audio_only, info.video.is_some());
    let timeout = (FFMPEG_TIMEOUT_SECS as f64).max(len * 2.0) as u64;
    if let Err(e) = run(&exe("ffmpeg"), &args, timeout) {
        let _ = std::fs::remove_file(&out); // no half-written clip left behind
        return Err(e);
    }
    let made = probe(&out, &out_rel).ok();
    let size = std::fs::metadata(&out).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
    Ok(CutResult {
        saved_to: out_rel.replace('\\', "/"),
        from: fmt_ts(from),
        to: fmt_ts(to),
        duration: made.map(|m| m.duration).unwrap_or_else(|| fmt_ts(len)),
        size_mb: (size * 10.0).round() / 10.0,
        exact,
        audio_only,
        note: if audio_only {
            "Saved the sound only. The original file was not changed.".into()
        } else if exact {
            "Cut exactly at the given times. The original file was not changed.".into()
        } else {
            "Fast cut (no re-encoding): it may start up to a few seconds early, at the nearest key frame. The original file was not changed.".into()
        },
    })
}

/// When to take pictures (pure; unit-tested): sorted, at least 1 s apart,
/// inside the video, at most `max`.
pub fn plan_frames(mode: &str, duration: f64, every: Option<f64>, at: &[f64], scenes: &[f64], max: usize) -> Vec<f64> {
    let last = (duration - 0.2).max(0.0);
    let mut t: Vec<f64> = match mode {
        "every" => {
            let step = every.unwrap_or(0.0).max(if duration > 0.0 { duration / max as f64 } else { 1.0 }).max(1.0);
            let mut v = Vec::new();
            let mut x = 0.0;
            while x <= last && v.len() < max {
                v.push(x);
                x += step;
            }
            v
        }
        "at" => at.to_vec(),
        // scenes: the first picture, then just after each change (after the fade)
        _ => std::iter::once(0.5f64.min(last)).chain(scenes.iter().map(|s| s + 0.7)).collect(),
    };
    t.retain(|x| *x >= 0.0 && *x <= last + 0.15);
    t.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let mut out: Vec<f64> = Vec::new();
    for x in t {
        if out.last().map(|l| x - l >= 1.0).unwrap_or(true) {
            out.push(x.min(last));
        }
    }
    out.truncate(max);
    out
}

#[derive(Serialize, Debug, Clone)]
pub struct FramesResult {
    pub folder: String,
    pub frames: Vec<String>,
    pub times: Vec<String>,
    pub mode: String,
    pub note: String,
}

/// Mutating: save pictures from a video into a NEW folder — at slide/scene
/// changes (default), every N seconds, or at given times.
#[allow(clippy::too_many_arguments)]
pub fn extract_frames(
    workspace: &crate::workspace::Workspace,
    rel: &str,
    mode: Option<&str>,
    every_seconds: Option<f64>,
    times: &[String],
    max_frames: Option<u32>,
    output_folder: Option<&str>,
) -> Result<FramesResult, String> {
    let path = media_path(workspace, rel)?;
    let info = probe(&path, rel)?;
    if info.video.is_none() {
        return Err(format!("'{}' has no picture (it is audio only).", rel));
    }
    let max = max_frames.unwrap_or(30).clamp(1, 60) as usize;
    let mode = match mode.unwrap_or(if !times.is_empty() { "at" } else if every_seconds.is_some() { "every" } else { "scenes" }).trim().to_lowercase().as_str() {
        "" | "scenes" | "scene" | "slides" => "scenes",
        "every" | "interval" => "every",
        "at" | "times" => "at",
        other => return Err(format!("mode '{}' is not supported: use scenes, every or at.", other)),
    };
    let at: Vec<f64> = times.iter().map(|t| parse_time(t)).collect::<Result<_, _>>()?;
    if mode == "at" && at.is_empty() {
        return Err("mode 'at' needs a list of times, e.g. [\"1:30\", \"4:10\"].".into());
    }
    let scenes = if mode == "scenes" { detect_scenes(&path, &info)? } else { Vec::new() };
    let plan = plan_frames(mode, info.duration_seconds, every_seconds, &at, &scenes, max);
    if plan.is_empty() {
        return Err("None of those times are inside the video.".into());
    }
    // a new folder next to the video: lecture_frames, lecture_frames_2, …
    let (dir, stem, _) = split_name(rel);
    let base = match output_folder.map(str::trim).filter(|o| !o.is_empty()) {
        Some(o) => o.trim_end_matches(['/', '\\']).to_string(),
        None => format!("{}{}_frames", dir, stem),
    };
    let mut folder = base.clone();
    let mut k = 2;
    while workspace.resolve(&folder)?.exists() {
        folder = format!("{}_{}", base, k);
        k += 1;
    }
    ensure_dir(workspace, &folder)?;
    let mut frames = Vec::new();
    for t in &plan {
        let name = format!("{}/frame_{}.jpg", folder, ts_for_file(*t));
        let out = workspace.resolve(&name)?;
        let args: Vec<String> = vec![
            "-hide_banner".into(), "-nostdin".into(), "-loglevel".into(), "error".into(), "-n".into(),
            "-protocol_whitelist".into(), "file".into(), "-ss".into(), format!("{:.3}", t), "-i".into(), file_arg(&path),
            "-frames:v".into(), "1".into(), "-vf".into(), "scale='min(1920,iw)':-2".into(), "-q:v".into(), "3".into(), file_arg(&out),
        ];
        run(&exe("ffmpeg"), &args, 120)?;
        if out.exists() {
            frames.push(name);
        }
    }
    let note = match mode {
        "scenes" if scenes.is_empty() => "No slide or scene changes were found, so only the first picture was saved. Try mode=every.".to_string(),
        "scenes" => format!("{} pictures: the start and each slide/scene change. read_image_text can read the text on them.", frames.len()),
        _ => format!("{} pictures saved. read_image_text can read the text on them.", frames.len()),
    };
    Ok(FramesResult { folder: folder.replace('\\', "/"), times: plan.iter().map(|t| fmt_ts(*t)).collect(), frames, mode: mode.to_string(), note })
}

// ---------------------------------------------------------------
// Phase 3: record_screen (Windows; privileged; never unattended)
// ---------------------------------------------------------------

pub const MAX_RECORD_SECS: u32 = 30 * 60;

/// Microphone names from `ffmpeg -list_devices true -f dshow -i dummy`.
pub fn parse_dshow_audio(stderr: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_audio = false; // older ffmpeg: a "DirectShow audio devices" header
    for line in stderr.lines() {
        if line.contains("DirectShow audio devices") {
            in_audio = true;
            continue;
        }
        if line.contains("DirectShow video devices") {
            in_audio = false;
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let (Some(a), Some(b)) = (line.find('"'), line.rfind('"')) else { continue };
        if b <= a + 1 {
            continue;
        }
        let name = &line[a + 1..b];
        if line.contains("(audio)") || (in_audio && !line.contains("(video)")) {
            if !out.iter().any(|n: &String| n == name) {
                out.push(name.to_string());
            }
        }
    }
    out
}

/// ffmpeg arguments for a screen recording (pure; unit-tested). Fragmented
/// MP4: if the app or PC stops suddenly, what was recorded still plays.
pub fn record_args(seconds: u32, mic: Option<&str>, out: &Path) -> Vec<String> {
    let mut a: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "error".into(), "-n".into()];
    a.extend(["-thread_queue_size".into(), "512".into(), "-f".into(), "gdigrab".into(), "-framerate".into(), "15".into(), "-draw_mouse".into(), "1".into(), "-i".into(), "desktop".into()]);
    if let Some(m) = mic {
        a.extend(["-thread_queue_size".into(), "512".into(), "-f".into(), "dshow".into(), "-i".into(), format!("audio={}", m)]);
        a.extend(["-map".into(), "0:v".into(), "-map".into(), "1:a".into()]);
    }
    a.extend(["-vf".into(), "scale='trunc(min(1920,iw)/2)*2':-2".into(), "-c:v".into(), "libx264".into(), "-preset".into(), "ultrafast".into(), "-crf".into(), "28".into(), "-pix_fmt".into(), "yuv420p".into()]);
    if mic.is_some() {
        a.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "128k".into()]);
    }
    a.extend(["-t".into(), seconds.to_string(), "-movflags".into(), "+frag_keyframe+empty_moov+default_base_moof".into(), file_arg(out)]);
    a
}

struct Recording {
    stdin: Option<std::process::ChildStdin>,
    started: Instant,
    seconds: u32,
    file: String,
    stop_asked: bool,
}

static RECORDING: Mutex<Option<Recording>> = Mutex::new(None);

#[derive(Serialize, Debug, Clone)]
pub struct RecordingState {
    pub recording: bool,
    pub elapsed_seconds: u64,
    pub seconds: u32,
    pub file: String,
}

/// For the "● Recording" banner (polled by the UI).
pub fn recording_state() -> RecordingState {
    match RECORDING.lock().ok().as_ref().and_then(|g| g.as_ref().map(|r| (r.started.elapsed().as_secs(), r.seconds, r.file.clone()))) {
        Some((e, s, f)) => RecordingState { recording: true, elapsed_seconds: e, seconds: s, file: f },
        None => RecordingState { recording: false, elapsed_seconds: 0, seconds: 0, file: String::new() },
    }
}

/// The banner's Stop button: asks ffmpeg to finish the file cleanly ("q").
pub fn stop_recording() -> bool {
    let Ok(mut g) = RECORDING.lock() else { return false };
    let Some(r) = g.as_mut() else { return false };
    r.stop_asked = true;
    if let Some(mut stdin) = r.stdin.take() {
        use std::io::Write;
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    true
}

#[derive(Serialize, Debug, Clone)]
pub struct RecordResult {
    pub saved_to: String,
    pub duration: String,
    pub size_mb: f64,
    pub microphone: Option<String>,
    pub stopped_early: bool,
    pub note: String,
}

fn list_mics() -> Vec<String> {
    let args: Vec<String> = ["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"].iter().map(|s| s.to_string()).collect();
    // ffmpeg exits with an error here by design ("dummy" is no device): read stderr anyway
    let mut cmd = Command::new(exe("ffmpeg"));
    cmd.args(&args).stdin(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.output().map(|o| parse_dshow_audio(&String::from_utf8_lossy(&o.stderr))).unwrap_or_default()
}

/// Privileged: record the screen (optionally with the microphone) into
/// recordings/screen-<date>.mp4. Waits until the time is up or the user presses
/// Stop on the banner. Never from a scheduled (unattended) run.
pub fn record_screen(workspace: &crate::workspace::Workspace, seconds: u32, with_audio: bool, output: Option<&str>) -> Result<RecordResult, String> {
    if crate::agent::is_unattended() {
        return Err("Screen recording is never allowed in a scheduled run: nobody is there to see the recording banner.".into());
    }
    if seconds == 0 || seconds > MAX_RECORD_SECS {
        return Err(format!("seconds must be 1 to {} (30 minutes).", MAX_RECORD_SECS));
    }
    if !cfg!(windows) {
        return Err("Screen recording works on Windows only.".into());
    }
    if RECORDING.lock().map(|g| g.is_some()).unwrap_or(true) {
        return Err("A screen recording is already running.".into());
    }
    let out_rel = match output.map(str::trim).filter(|o| !o.is_empty()) {
        Some(o) if o.to_lowercase().ends_with(".mp4") => o.to_string(),
        Some(o) => return Err(format!("output '{}' must end in .mp4", o)),
        None => format!("recordings/screen-{}.mp4", chrono::Local::now().format("%Y-%m-%d_%H-%M-%S")),
    };
    let (dir, _, _) = split_name(&out_rel);
    ensure_dir(workspace, &dir)?;
    let out = workspace.resolve(&out_rel)?;
    if out.exists() {
        return Err(format!("'{}' already exists.", out_rel));
    }
    let mut note = String::new();
    let mic = if with_audio {
        let m = list_mics().into_iter().next();
        if m.is_none() {
            note.push_str("No microphone was found, so the recording has no sound. ");
        }
        m
    } else {
        None
    };
    let mut cmd = Command::new(exe("ffmpeg"));
    cmd.args(record_args(seconds, mic.as_deref(), &out)).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { NOT_SET_UP.to_string() } else { format!("Could not start ffmpeg: {}", e) })?;
    let mut se = child.stderr.take().unwrap();
    let t_err = std::thread::spawn(move || { let mut s = String::new(); let _ = std::io::Read::read_to_string(&mut se, &mut s); s });
    if let Ok(mut g) = RECORDING.lock() {
        *g = Some(Recording { stdin: child.stdin.take(), started: Instant::now(), seconds, file: out_rel.clone(), stop_asked: false });
    }
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {}
            Err(_) => break None,
        }
        if started.elapsed() > Duration::from_secs(seconds as u64 + 60) {
            let _ = child.kill();
            break None;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let stop_asked = RECORDING.lock().ok().and_then(|mut g| g.take()).map(|r| r.stop_asked).unwrap_or(false);
    let err = t_err.join().unwrap_or_default();
    let elapsed = started.elapsed().as_secs_f64();
    if !out.exists() || std::fs::metadata(&out).map(|m| m.len() < 1000).unwrap_or(true) {
        let _ = std::fs::remove_file(&out);
        let last: String = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(300).collect();
        return Err(format!("The recording failed{}.", if last.is_empty() { String::new() } else { format!(": {}", last) }));
    }
    if status.map(|s| !s.success()).unwrap_or(true) && !stop_asked {
        note.push_str("ffmpeg stopped unexpectedly; what was recorded up to then is saved. ");
    }
    let size = std::fs::metadata(&out).map(|m| m.len() as f64 / 1_048_576.0).unwrap_or(0.0);
    note.push_str("Everything on the screen is in this video: check it before sharing.");
    Ok(RecordResult {
        saved_to: out_rel,
        duration: fmt_ts(elapsed.min(seconds as f64)),
        size_mb: (size * 10.0).round() / 10.0,
        microphone: mic,
        stopped_early: stop_asked,
        note,
    })
}

// ---------------------------------------------------------------
// Tests: `cargo test video`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn seg(a: f64, b: f64, t: &str) -> Segment {
        Segment { start: a, end: b, text: t.into() }
    }

    #[test]
    fn video_times_are_parsed_and_formatted() {
        assert_eq!(fmt_ts(65.9), "01:05");
        assert_eq!(fmt_ts(3725.0), "1:02:05");
        assert_eq!(parse_time("90").unwrap(), 90.0);
        assert_eq!(parse_time("1:30").unwrap(), 90.0);
        assert_eq!(parse_time("01:02:03").unwrap(), 3723.0);
        assert_eq!(parse_time("").unwrap(), 0.0);
        assert!(parse_time("ten").is_err() && parse_time("1:2:3:4").is_err());
    }

    #[test]
    fn video_whisper_timestamps_are_read() {
        let out = "\n[00:00:00.000 --> 00:00:04.200]   Welcome to the lecture.\n[00:00:04.200 --> 00:00:06.000]   [BLANK_AUDIO]\n[00:01:30,500 --> 00:01:35.000]  Bubble sort.\nnoise line\n";
        let s = parse_timed(out);
        assert_eq!(s, vec![seg(0.0, 4.2, "Welcome to the lecture."), seg(90.5, 95.0, "Bubble sort.")]);
    }

    #[test]
    fn video_transcript_is_paged_into_timestamped_lines() {
        let segs: Vec<Segment> = (0..60).map(|i| seg(i as f64 * 10.0, i as f64 * 10.0 + 10.0, &format!("sentence number {} with some words in it", i))).collect();
        let (lines, next) = page(&segs, 0.0, None, 400);
        assert!(lines[0].starts_with("[00:00] sentence number 0") && lines[1].starts_with("[00:20]"), "{:?}", lines);
        assert!(lines.join("\n").len() <= 400);
        let next = next.expect("more pages");
        let (lines2, _) = page(&segs, next, None, 400);
        assert!(lines2[0].starts_with(&format!("[{}]", fmt_ts(next))), "the next page starts where the last stopped");
        // the whole transcript, page by page, loses nothing
        let (mut from, mut all) = (0.0, String::new());
        loop {
            let (l, n) = page(&segs, from, None, 400);
            all.push_str(&l.join(" "));
            match n { Some(n) => from = n, None => break }
        }
        assert!((0..60).all(|i| all.contains(&format!("number {} ", i))));
        // a window
        let (w, n) = page(&segs, 100.0, Some(140.0), 4000);
        assert!(w[0].starts_with("[01:40]") && w.join(" ").contains("number 13 ") && !w.join(" ").contains("number 14 ") && n.is_none(), "{:?}", w);
        assert!(page(&[], 0.0, None, 400).0.is_empty());
    }

    #[test]
    fn video_overview_covers_the_whole_video_in_one_page() {
        let segs: Vec<Segment> = (0..360).map(|i| seg(i as f64 * 10.0, i as f64 * 10.0 + 10.0, &format!("part {} of the talk, said at some length so lines get long", i))).collect();
        let o = overview(&segs, 3600.0, PAGE_CHARS);
        let text = o.join("\n");
        assert!(text.len() <= PAGE_CHARS + 50, "{}", text.len());
        assert!(o[0].starts_with("[00:00]") && o.last().unwrap().starts_with("[") && o.len() >= 30, "{} lines", o.len());
        assert!(o.iter().any(|l| l.starts_with("[59:")) || o.iter().any(|l| l.starts_with("[58:")) || o.iter().any(|l| l.starts_with("[56:")), "reaches the end: {:?}", o.last());
    }

    #[test]
    fn video_scene_changes_are_read_from_showinfo() {
        let err = "[Parsed_showinfo_3 @ 0x1] n:   0 pts:  2 pts_time:0.5 duration\n[Parsed_showinfo_3 @ 0x1] n:   1 pts: 40 pts_time:20 dur\n[Parsed_showinfo_3 @ 0x1] n:   2 pts: 42 pts_time:21.5 dur\n[Parsed_showinfo_3 @ 0x1] n:   3 pts: 95 pts_time:47.25 x\n";
        assert_eq!(parse_scenes(err), vec![20.0, 47.25], "the first second and changes under 5 s apart are dropped");
    }

    #[test]
    fn video_probe_output_is_read_and_playlists_refused() {
        let json = r#"{"streams":[{"codec_type":"video","codec_name":"h264","width":1920,"height":1080,"avg_frame_rate":"30000/1001","disposition":{"attached_pic":0}},{"codec_type":"audio","codec_name":"aac","channels":2,"sample_rate":"48000"}],
            "format":{"format_name":"mov,mp4,m4a,3gp,3g2,mj2","duration":"754.120000","size":"52428800","tags":{"title":"Lecture 5"}}}"#;
        let i = parse_probe("lecture.mp4", json).unwrap();
        assert_eq!((i.duration.as_str(), i.size_mb, i.title.as_deref()), ("12:34", 50.0, Some("Lecture 5")));
        assert_eq!(i.video.as_ref().unwrap().fps, 29.97);
        assert_eq!(i.audio.as_ref().unwrap().sample_rate, 48000);
        // MP3 with cover art: not a video
        let mp3 = r#"{"streams":[{"codec_type":"audio","codec_name":"mp3","channels":2,"sample_rate":"44100"},{"codec_type":"video","codec_name":"mjpeg","width":500,"height":500,"disposition":{"attached_pic":1}}],"format":{"format_name":"mp3","duration":"61"}}"#;
        assert!(parse_probe("song.mp3", mp3).unwrap().video.is_none());
        let hls = r#"{"streams":[],"format":{"format_name":"hls","duration":"10"}}"#;
        assert!(parse_probe("evil.mp4", hls).unwrap_err().contains("playlist"));
        assert!(parse_probe("x.mp4", "not json").is_err());
    }

    #[test]
    fn video_only_media_files_inside_the_workspace_are_read() {
        let dir = std::env::temp_dir().join(format!("aicw_video_ws_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("list.m3u8"), "#EXTM3U\nhttp://127.0.0.1/x.ts\n").unwrap();
        let ws = crate::workspace::Workspace::new(dir.to_str().unwrap()).unwrap();
        assert!(media_path(&ws, "list.m3u8").unwrap_err().contains("not a video"));
        assert!(media_path(&ws, "../outside.mp4").is_err());
        assert!(media_path(&ws, "missing.mp4").unwrap_err().contains("does not exist"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real ffmpeg/ffprobe (skipped where they are not installed) + a fake
    /// whisper-cli that prints timestamped lines: the whole pipeline, including
    /// the cache, paging, scene changes and deleting the temporary sound.
    #[cfg(unix)]
    #[test]
    fn video_pipeline_with_real_ffmpeg_and_fake_whisper() {
        use std::os::unix::fs::PermissionsExt;
        if Command::new("ffmpeg").arg("-version").output().is_err() || Command::new("ffprobe").arg("-version").output().is_err() {
            eprintln!("ffmpeg not installed: skipped");
            return;
        }
        let _guard = crate::tools::voice::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("aicw_video_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (ws_dir, wdir) = (root.join("ws"), root.join("whisper"));
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::create_dir_all(&wdir).unwrap();
        // 12 s video: 6 s red then 6 s blue (one scene change at 6 s), with a tone
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "color=c=red:s=160x120:d=6:r=10",
                "-f", "lavfi", "-i", "color=c=blue:s=160x120:d=6:r=10",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=12",
                "-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0[v]", "-map", "[v]", "-map", "2:a",
                "-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(ws_dir.join("talk.mp4"))
            .status()
            .unwrap();
        assert!(made.success());
        let cli = wdir.join("whisper-cli");
        std::fs::write(&cli, "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in *.wav) test -f \"$a\" || echo 'NO WAV';; -nt) echo 'GOT -nt';; esac; done\necho '[00:00:00.000 --> 00:00:05.000]   Welcome to the talk.'\necho '[00:00:06.000 --> 00:00:11.000]   Now the blue part.'\ndate +%N >> \"$(dirname \"$0\")/calls\"\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(wdir.join("ggml-base.bin"), vec![0u8; 2000]).unwrap();
        std::env::set_var("AICOWORKER_WHISPER_DIR", &wdir);
        std::env::remove_var("AICOWORKER_VIDEO_MOCK");
        let ws = crate::workspace::Workspace::new(ws_dir.to_str().unwrap()).unwrap();

        let info = video_info(&ws, "talk.mp4").unwrap();
        assert_eq!((info.duration.as_str(), info.video.as_ref().unwrap().width), ("00:12", 160));
        assert!(info.audio.is_some());

        let t = transcribe_video(&ws, "talk.mp4", None, false, None, None, None, true).unwrap();
        assert_eq!(t.transcript, "[00:00] Welcome to the talk. Now the blue part.", "{:?}", t);
        assert!(!t.transcript.contains("NO WAV") && !t.transcript.contains("GOT -nt"));
        let scenes = t.scene_changes.clone().unwrap();
        assert!(scenes.iter().any(|s| s == "00:05" || s == "00:06"), "{:?}", scenes);
        // second call: from the cache (whisper not run again), a later window
        let t2 = transcribe_video(&ws, "talk.mp4", None, false, Some("0:06"), None, None, false).unwrap();
        assert!(t2.transcript.starts_with("[00:06] Now the blue part."), "{:?}", t2);
        assert_eq!(std::fs::read_to_string(wdir.join("calls")).unwrap().lines().count(), 1, "whisper ran once");
        let leftovers = std::fs::read_dir(std::env::temp_dir()).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().starts_with(&format!("aicw-video-{}-", std::process::id()))).count();
        assert_eq!(leftovers, 0, "the temporary sound is deleted");
        std::env::remove_var("AICOWORKER_WHISPER_DIR");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn video_mock_answers_for_the_benchmark() {
        let _guard = crate::tools::voice::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("aicw_video_mock_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mock = dir.join("video_mock.json");
        std::fs::write(&mock, r#"{"lecture.mp4":{"duration_seconds":125,"segments":[[0,5,"Hello."],[90,95,"Bubble sort."]],"scene_changes":[88]}}"#).unwrap();
        std::env::set_var("AICOWORKER_VIDEO_MOCK", &mock);
        let ws = crate::workspace::Workspace::new(dir.to_str().unwrap()).unwrap();
        assert_eq!(video_info(&ws, "lecture.mp4").unwrap().duration, "02:05");
        let t = transcribe_video(&ws, "lecture.mp4", None, false, None, None, None, true).unwrap();
        assert_eq!(t.transcript, "[00:00] Hello.\n[01:30] Bubble sort.");
        assert_eq!(t.scene_changes.unwrap(), vec!["01:28".to_string()]);
        assert!(video_info(&ws, "other.mp4").unwrap_err().contains("does not exist"));
        std::env::set_var("AICOWORKER_VIDEO_MOCK", dir.join("none.json"));
        assert!(video_info(&ws, "lecture.mp4").unwrap_err().contains("not set up"));
        std::env::remove_var("AICOWORKER_VIDEO_MOCK");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn video_clip_names_and_arguments() {
        assert_eq!(ts_for_file(90.5), "01m30s");
        assert_eq!(ts_for_file(3725.0), "1h02m05s");
        assert_eq!(clip_name("talks/lecture.mp4", 90.0, 250.0, false), "talks/lecture_01m30s-04m10s.mp4");
        assert_eq!(clip_name("lecture.MKV", 0.0, 10.0, true), "lecture_00m00s-00m10s.mp3");
        let a = cut_args(Path::new("in.mp4"), Path::new("out.mp4"), 90.0, 160.0, true, false, true).join(" ");
        assert!(a.contains("-n ") && a.contains("-ss 90.000 -i file:in.mp4 -t 160.000") && a.contains("libx264") && a.ends_with("file:out.mp4"), "{}", a);
        let fast = cut_args(Path::new("in.mp4"), Path::new("out.mp4"), 0.0, 5.0, false, false, true).join(" ");
        assert!(fast.contains("-c copy") && !fast.contains("libx264"), "{}", fast);
        let snd = cut_args(Path::new("in.mp4"), Path::new("out.mp3"), 0.0, 5.0, true, true, true).join(" ");
        assert!(snd.contains("-vn") && snd.contains("libmp3lame"), "{}", snd);
    }

    #[test]
    fn video_frame_times_are_planned() {
        assert_eq!(plan_frames("scenes", 742.0, None, &[], &[89.0, 249.0, 249.5], 30), vec![0.5, 89.7, 249.7], "changes under 1 s apart give one picture");
        assert_eq!(plan_frames("every", 100.0, Some(30.0), &[], &[], 30), vec![0.0, 30.0, 60.0, 90.0]);
        assert_eq!(plan_frames("every", 3600.0, Some(1.0), &[], &[], 10).len(), 10, "capped, and spread over the whole video");
        assert_eq!(plan_frames("at", 100.0, None, &[150.0, 10.0, 10.4, 50.0], &[], 30), vec![10.0, 50.0], "outside / too close dropped, sorted");
    }

    #[test]
    fn video_microphones_are_listed_and_recording_args_built() {
        let new_style = "[dshow @ 01] \"Integrated Webcam\" (video)\n[dshow @ 01]   Alternative name \"@device_pnp_x\"\n[dshow @ 01] \"Microphone Array (Realtek(R) Audio)\" (audio)\n[dshow @ 01]   Alternative name \"@device_cm_y\"\n";
        assert_eq!(parse_dshow_audio(new_style), vec!["Microphone Array (Realtek(R) Audio)".to_string()]);
        let old_style = "[dshow @ 02] DirectShow video devices\n[dshow @ 02]  \"USB Camera\"\n[dshow @ 02] DirectShow audio devices\n[dshow @ 02]  \"Headset Mic\"\n";
        assert_eq!(parse_dshow_audio(old_style), vec!["Headset Mic".to_string()]);
        let a = record_args(60, Some("Headset Mic"), Path::new("rec.mp4")).join(" ");
        assert!(a.contains("-f gdigrab") && a.contains("-i desktop") && a.contains("-f dshow -i audio=Headset Mic") && a.contains("-t 60") && a.contains("frag_keyframe") && a.ends_with("file:rec.mp4"), "{}", a);
        assert!(!record_args(10, None, Path::new("r.mp4")).join(" ").contains("dshow"));
        assert!(!recording_state().recording && !stop_recording());
    }

    #[test]
    fn video_screen_recording_is_refused_when_unattended_or_too_long() {
        let dir = std::env::temp_dir().join(format!("aicw_rec_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = crate::workspace::Workspace::new(dir.to_str().unwrap()).unwrap();
        assert!(record_screen(&ws, 0, false, None).is_err());
        assert!(record_screen(&ws, MAX_RECORD_SECS + 1, false, None).is_err());
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let r = rt.block_on(crate::agent::UNATTENDED.scope(true, async { record_screen(&ws, 10, false, None) }));
        assert!(r.unwrap_err().contains("scheduled run"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Real ffmpeg (skipped where not installed): cut a clip, save only the
    /// sound, take pictures at scene changes, never overwrite, and turn an
    /// mp3 into WAV for transcribe_audio.
    #[cfg(unix)]
    #[test]
    fn video_cut_frames_and_audio_with_real_ffmpeg() {
        if Command::new("ffmpeg").arg("-version").output().is_err() || Command::new("ffprobe").arg("-version").output().is_err() {
            eprintln!("ffmpeg not installed: skipped");
            return;
        }
        let _guard = crate::tools::voice::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        std::env::remove_var("AICOWORKER_VIDEO_MOCK");
        let root = std::env::temp_dir().join(format!("aicw_video2_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let made = Command::new("ffmpeg")
            .args(["-hide_banner", "-loglevel", "error", "-y",
                "-f", "lavfi", "-i", "color=c=red:s=160x120:d=6:r=10",
                "-f", "lavfi", "-i", "color=c=blue:s=160x120:d=6:r=10",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=12",
                "-filter_complex", "[0:v][1:v]concat=n=2:v=1:a=0[v]", "-map", "[v]", "-map", "2:a",
                "-c:v", "mpeg4", "-c:a", "aac", "-shortest"])
            .arg(root.join("talk.mp4"))
            .status()
            .unwrap();
        assert!(made.success());
        let ws = crate::workspace::Workspace::new(root.to_str().unwrap()).unwrap();

        let c = cut_video(&ws, "talk.mp4", Some("0:02"), Some("0:07"), None, false, None).unwrap();
        assert_eq!((c.saved_to.as_str(), c.exact), ("talk_00m02s-00m07s.mp4", true));
        let d = parse_time(&c.duration).unwrap();
        assert!((4.0..=6.0).contains(&d), "about 5 s: {}", c.duration);
        assert!(cut_video(&ws, "talk.mp4", Some("0:02"), Some("0:07"), None, false, None).unwrap_err().contains("already exists"), "never overwrites");
        let snd = cut_video(&ws, "talk.mp4", None, None, Some("sound/talk.mp3"), true, None).unwrap();
        assert!(root.join("sound/talk.mp3").exists() && snd.audio_only);
        assert!(cut_video(&ws, "talk.mp4", Some("0:20"), None, None, false, None).unwrap_err().contains("after the end"));
        assert!(cut_video(&ws, "talk.mp4", None, None, Some("../out.mp4"), false, None).is_err(), "output stays in the workspace");

        let f = extract_frames(&ws, "talk.mp4", None, None, &[], None, None).unwrap();
        assert_eq!(f.folder, "talk_frames");
        assert!(f.frames.len() == 2 && f.frames[0] == "talk_frames/frame_00m00s.jpg", "{:?}", f);
        let f2 = extract_frames(&ws, "talk.mp4", Some("every"), Some(4.0), &[], None, None).unwrap();
        assert_eq!((f2.folder.as_str(), f2.frames.len()), ("talk_frames_2", 3), "a new folder, never mixed with the old one");
        assert!(extract_frames(&ws, "sound/talk.mp3", None, None, &[], None, None).unwrap_err().contains("no picture"));

        let wav = audio_wav_bytes(&ws, "sound/talk.mp3").unwrap();
        let pcm = crate::tools::voice::read_wav(&wav).unwrap();
        assert_eq!(pcm.rate, 16_000);
        assert!(pcm.samples.len() > 16_000 * 10);
        let _ = std::fs::remove_dir_all(&root);
    }
}

//! File cleanup: find_duplicates and folder_sizes (safe), bulk_rename and
//! organize_files (mutating, with a dry_run preview).
//!
//! Safety:
//! - every path goes through Workspace::resolve; the walker never follows symlinks or
//!   junctions and skips the app's internal folder, so nothing outside is listed or touched;
//! - nothing is ever overwritten: a name that is taken gets " (1)", " (2)"…;
//! - bulk_rename is all-or-nothing: every new name is checked first, the renames go
//!   through temporary names (so swaps like a→b, b→a work), and anything already
//!   renamed is put back if one step fails;
//! - nothing here deletes files.

use crate::workspace::{Workspace, INTERNAL_DIR};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

const MAX_FILES: usize = 20_000;
const MAX_DEPTH: usize = 25;
const MAX_HASH_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GB read for duplicate checks
const MAX_RENAME: usize = 2_000;
const MAX_ORGANIZE: usize = 5_000;

// ================================================================ walking

struct Entry {
    path: PathBuf,
    rel: String,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

/// Files under `dir` (not following links), with paths relative to the workspace root.
fn walk(ws: &Workspace, dir: &Path, recursive: bool) -> Result<(Vec<Entry>, bool), String> {
    let mut out = Vec::new();
    let mut truncated = false;
    let mut stack = vec![(dir.to_path_buf(), 0usize)];
    while let Some((d, depth)) = stack.pop() {
        let rd = match std::fs::read_dir(&d) {
            Ok(r) => r,
            Err(e) if d == dir => return Err(format!("Cannot read the folder: {}", e)),
            Err(_) => continue, // a subfolder we may not read: skip it
        };
        let mut items: Vec<_> = rd.flatten().collect();
        items.sort_by_key(|e| e.file_name());
        for e in items {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_symlink() {
                continue; // never follow links/junctions out of the workspace
            }
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if ft.is_dir() {
                if name.eq_ignore_ascii_case(INTERNAL_DIR) || is_reparse_point(&p) {
                    continue;
                }
                if recursive && depth < MAX_DEPTH {
                    stack.push((p, depth + 1));
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            if out.len() >= MAX_FILES {
                truncated = true;
                break;
            }
            let meta = e.metadata().ok();
            out.push(Entry {
                rel: rel_of(ws, &p),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                modified: meta.and_then(|m| m.modified().ok()),
                path: p,
            });
        }
        if truncated {
            break;
        }
    }
    out.sort_by(|a, b| a.rel.cmp(&b.rel));
    Ok((out, truncated))
}

#[cfg(windows)]
fn is_reparse_point(p: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::symlink_metadata(p).map(|m| m.file_attributes() & 0x400 != 0).unwrap_or(false)
}
#[cfg(not(windows))]
fn is_reparse_point(_p: &Path) -> bool {
    false
}

fn rel_of(ws: &Workspace, p: &Path) -> String {
    p.strip_prefix(ws.root()).map(|r| r.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| p.to_string_lossy().to_string())
}

fn folder(ws: &Workspace, args: &Value) -> Result<(PathBuf, String), String> {
    let rel = args.get("relative_path").and_then(|v| v.as_str()).unwrap_or(".").trim();
    let rel = if rel.is_empty() { "." } else { rel };
    let p = ws.resolve(rel)?;
    if !p.is_dir() {
        return Err(format!("'{}' is not a folder in the workspace.", rel));
    }
    Ok((p, rel.to_string()))
}

pub fn human(b: u64) -> String {
    let f = b as f64;
    if f >= 1024f64.powi(3) {
        format!("{:.1} GB", f / 1024f64.powi(3))
    } else if f >= 1024f64.powi(2) {
        format!("{:.1} MB", f / 1024f64.powi(2))
    } else if f >= 1024.0 {
        format!("{:.0} KB", f / 1024.0)
    } else {
        format!("{} B", b)
    }
}

fn ext_of(p: &str) -> String {
    Path::new(p).extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase()
}

fn category(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" | "png" | "gif" | "bmp" | "webp" | "heic" | "heif" | "tif" | "tiff" | "svg" | "raw" | "cr2" | "nef" | "ico" => "Pictures",
        "mp4" | "mkv" | "mov" | "avi" | "wmv" | "webm" | "m4v" | "flv" | "3gp" => "Videos",
        "mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "wma" | "opus" => "Music",
        "pdf" | "doc" | "docx" | "odt" | "rtf" | "txt" | "md" | "xls" | "xlsx" | "ods" | "csv" | "ppt" | "pptx" | "odp" | "epub" | "tex" => "Documents",
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "tgz" => "Archives",
        "exe" | "msi" | "msix" | "appx" | "bat" | "cmd" | "ps1" | "apk" | "dmg" | "iso" | "jar" => "Installers",
        "py" | "rs" | "js" | "ts" | "tsx" | "jsx" | "java" | "c" | "cpp" | "h" | "cs" | "go" | "html" | "css" | "json" | "xml" | "yml" | "yaml" | "ipynb" | "sql" | "sh" => "Code",
        "" => "Other",
        _ => "Other",
    }
}

fn date_of(t: Option<std::time::SystemTime>) -> String {
    t.map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d").to_string()).unwrap_or_default()
}

/// A free name next to `p`: "name (1).ext", "name (2).ext"…, also avoiding `taken`.
fn free_target(p: &Path, taken: &HashSet<String>) -> PathBuf {
    let key = |q: &Path| q.to_string_lossy().to_lowercase();
    if !p.exists() && !taken.contains(&key(p)) {
        return p.to_path_buf();
    }
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("file").to_string();
    let ext = p.extension().and_then(|s| s.to_str()).map(|e| format!(".{}", e)).unwrap_or_default();
    let dir = p.parent().map(|d| d.to_path_buf()).unwrap_or_default();
    (1..100_000).map(|i| dir.join(format!("{} ({}){}", stem, i, ext))).find(|c| !c.exists() && !taken.contains(&key(c))).unwrap_or_else(|| p.to_path_buf())
}

// ================================================================ find_duplicates

fn sha256_file(p: &Path, budget: &mut u64) -> Option<String> {
    let mut f = std::fs::File::open(p).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        if *budget < n as u64 {
            return None;
        }
        *budget -= n as u64;
        h.update(&buf[..n]);
    }
    Some(h.finalize().iter().take(16).map(|b| format!("{:02x}", b)).collect())
}

pub fn find_duplicates(ws: &Workspace, args: &Value) -> Result<Value, String> {
    let (dir, rel) = folder(ws, args)?;
    let recursive = args.get("recursive").and_then(|v| v.as_bool()).unwrap_or(true);
    let min = args.get("min_size_kb").and_then(|v| v.as_f64()).map(|k| (k * 1024.0) as u64).unwrap_or(1);
    let exts: Option<HashSet<String>> = args.get("extensions").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(|s| s.trim_start_matches('.').to_lowercase()).collect());
    let (files, truncated) = walk(ws, &dir, recursive)?;
    let scanned = files.len();
    let files: Vec<Entry> = files.into_iter().filter(|f| f.size >= min.max(1)).filter(|f| exts.as_ref().map(|s| s.contains(&ext_of(&f.rel))).unwrap_or(true)).collect();
    // only files that share a size can be identical; hash those
    let mut by_size: HashMap<u64, Vec<&Entry>> = HashMap::new();
    for f in &files {
        by_size.entry(f.size).or_default().push(f);
    }
    let mut budget = MAX_HASH_BYTES;
    let mut skipped = 0usize;
    let mut groups: Vec<(u64, Vec<&Entry>)> = Vec::new();
    for (size, same) in by_size.into_iter().filter(|(_, v)| v.len() > 1) {
        let mut by_hash: HashMap<String, Vec<&Entry>> = HashMap::new();
        for f in same {
            match sha256_file(&f.path, &mut budget) {
                Some(h) => by_hash.entry(h).or_default().push(f),
                None => skipped += 1,
            }
        }
        for (_, g) in by_hash.into_iter().filter(|(_, g)| g.len() > 1) {
            groups.push((size, g));
        }
    }
    // biggest waste first
    groups.sort_by(|a, b| (b.0 * (b.1.len() as u64 - 1)).cmp(&(a.0 * (a.1.len() as u64 - 1))).then(a.1[0].rel.cmp(&b.1[0].rel)));
    let wasted: u64 = groups.iter().map(|(s, g)| s * (g.len() as u64 - 1)).sum();
    let extras: usize = groups.iter().map(|(_, g)| g.len() - 1).sum();
    let shown: Vec<Value> = groups
        .iter()
        .take(100)
        .map(|(size, g)| {
            // suggest keeping the oldest copy (ties: the shortest path), the rest are extras
            let mut g = g.clone();
            g.sort_by(|a, b| a.modified.cmp(&b.modified).then(a.rel.len().cmp(&b.rel.len())).then(a.rel.cmp(&b.rel)));
            json!({
                "size": human(*size),
                "copies": g.len(),
                "keep": g[0].rel,
                "extras": g[1..].iter().map(|f| f.rel.clone()).collect::<Vec<_>>(),
            })
        })
        .collect();
    let mut notes = Vec::new();
    if truncated {
        notes.push(format!("Only the first {} files were checked.", MAX_FILES));
    }
    if skipped > 0 {
        notes.push(format!("{} files could not be read (or the 4 GB read limit was reached) and were not compared.", skipped));
    }
    if groups.len() > 100 {
        notes.push(format!("Showing 100 of {} duplicate groups.", groups.len()));
    }
    Ok(json!({
        "folder": rel,
        "files_checked": scanned,
        "duplicate_groups": groups.len(),
        "extra_copies": extras,
        "wasted": human(wasted),
        "wasted_bytes": wasted,
        "groups": shown,
        "notes": notes,
        "note": "Same content = same SHA-256 checksum, whatever the names. 'keep' is a suggestion (the oldest copy). Nothing was changed; to remove extras, move them (move_rename) or ask the user before deleting.",
    }))
}

// ================================================================ folder_sizes

pub fn folder_sizes(ws: &Workspace, args: &Value) -> Result<Value, String> {
    let (dir, rel) = folder(ws, args)?;
    let top = args.get("top").and_then(|v| v.as_u64()).unwrap_or(15).clamp(1, 100) as usize;
    let (files, truncated) = walk(ws, &dir, true)?;
    let total: u64 = files.iter().map(|f| f.size).sum();
    let base = rel_of(ws, &dir);
    let base_prefix = if base.is_empty() { String::new() } else { format!("{}/", base) };
    // size per direct subfolder ("(files here)" for files directly in the folder)
    let mut subs: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    let mut types: BTreeMap<&'static str, (u64, usize)> = BTreeMap::new();
    for f in &files {
        let inside = f.rel.strip_prefix(&base_prefix).unwrap_or(&f.rel);
        let key = match inside.split_once('/') {
            Some((first, _)) => format!("{}/", first),
            None => "(files directly in this folder)".to_string(),
        };
        let e = subs.entry(key).or_insert((0, 0));
        e.0 += f.size;
        e.1 += 1;
        let t = types.entry(category(&ext_of(&f.rel))).or_insert((0, 0));
        t.0 += f.size;
        t.1 += 1;
    }
    let pct = |b: u64| if total == 0 { 0.0 } else { (b as f64 * 1000.0 / total as f64).round() / 10.0 };
    let mut subs: Vec<(String, (u64, usize))> = subs.into_iter().collect();
    subs.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    let mut types: Vec<(&str, (u64, usize))> = types.into_iter().collect();
    types.sort_by(|a, b| b.1 .0.cmp(&a.1 .0));
    let mut biggest: Vec<&Entry> = files.iter().collect();
    biggest.sort_by(|a, b| b.size.cmp(&a.size));
    Ok(json!({
        "folder": rel,
        "total": human(total),
        "total_bytes": total,
        "files": files.len(),
        "truncated": truncated,
        "subfolders": subs.iter().take(top).map(|(n, (b, c))| json!({ "name": n, "size": human(*b), "bytes": b, "files": c, "percent": pct(*b) })).collect::<Vec<_>>(),
        "by_type": types.iter().map(|(n, (b, c))| json!({ "type": n, "size": human(*b), "bytes": b, "files": c, "percent": pct(*b) })).collect::<Vec<_>>(),
        "largest_files": biggest.iter().take(top).map(|f| json!({ "path": f.rel, "size": human(f.size), "bytes": f.size, "modified": date_of(f.modified) })).collect::<Vec<_>>(),
    }))
}

// ================================================================ bulk_rename

const RESERVED: [&str; 22] = ["con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8", "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9"];

fn check_name(n: &str) -> Result<(), String> {
    if n.is_empty() || n.len() > 200 {
        return Err("a new name is empty or too long".into());
    }
    if n.chars().any(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32) {
        return Err(format!("'{}' has a character Windows does not allow in names (< > : \" / \\ | ? *)", n));
    }
    if n.ends_with('.') || n.ends_with(' ') || n.starts_with(' ') {
        return Err(format!("'{}' starts or ends with a space or ends with a dot", n));
    }
    let stem = n.split('.').next().unwrap_or("").to_lowercase();
    if RESERVED.contains(&stem.as_str()) {
        return Err(format!("'{}' is a reserved name on Windows", n));
    }
    if n == "." || n == ".." || n.eq_ignore_ascii_case(INTERNAL_DIR) {
        return Err(format!("'{}' can't be used as a name", n));
    }
    Ok(())
}

/// "lec 10" after "lec 2": compare runs of digits as numbers.
fn natural_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut x, mut y) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (x.peek().copied(), y.peek().copied()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, _) => return std::cmp::Ordering::Less,
            (_, None) => return std::cmp::Ordering::Greater,
            (Some(c), Some(d)) if c.is_ascii_digit() && d.is_ascii_digit() => {
                let mut n1 = String::new();
                while let Some(c) = x.peek().copied().filter(|c| c.is_ascii_digit()) {
                    n1.push(c);
                    x.next();
                }
                let mut n2 = String::new();
                while let Some(d) = y.peek().copied().filter(|d| d.is_ascii_digit()) {
                    n2.push(d);
                    y.next();
                }
                let (t1, t2) = (n1.trim_start_matches('0'), n2.trim_start_matches('0'));
                let o = t1.len().cmp(&t2.len()).then(t1.cmp(t2));
                if o != std::cmp::Ordering::Equal {
                    return o;
                }
            }
            (Some(c), Some(d)) => {
                if c != d {
                    return c.cmp(&d);
                }
                x.next();
                y.next();
            }
        }
    }
}

/// Simple wildcard match: * any text, ? one character (case-insensitive).
fn wildcard(pat: &str, name: &str) -> bool {
    fn go(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|i| go(&p[1..], &n[i..])),
            Some('?') => !n.is_empty() && go(&p[1..], &n[1..]),
            Some(c) => !n.is_empty() && n[0] == *c && go(&p[1..], &n[1..]),
        }
    }
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let n: Vec<char> = name.to_lowercase().chars().collect();
    go(&p, &n)
}

fn title_case(s: &str) -> String {
    let mut out = String::new();
    let mut up = true;
    for c in s.chars() {
        if up && c.is_alphabetic() {
            out.extend(c.to_uppercase());
            up = false;
        } else {
            out.extend(c.to_lowercase());
        }
        if c == ' ' || c == '-' || c == '_' {
            up = true;
        }
    }
    out
}

/// The first whole number in a name ("ML lec 10 final" → 10).
fn first_number(stem: &str) -> Option<u64> {
    let digits: String = stem.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// Fills "{n}", "{n:02}", "{num}", "{num:02}", "{name}", "{ext}", "{date}" in a pattern.
fn fill(pattern: &str, n: usize, stem: &str, ext: &str, date: &str) -> Result<String, String> {
    let mut out = String::new();
    let mut rest = pattern;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let j = rest[i..].find('}').ok_or("a '{' in the pattern has no closing '}'")? + i;
        let tok = &rest[i + 1..j];
        match tok {
            "n" => out.push_str(&n.to_string()),
            "name" => out.push_str(stem),
            "ext" => out.push_str(ext),
            "date" => out.push_str(date),
            t if t.starts_with("n:") => {
                let w: usize = t[2..].trim_start_matches('0').parse().unwrap_or(t[2..].len()).min(9);
                out.push_str(&format!("{:0width$}", n, width = w.max(1)));
            }
            t if t == "num" || t.starts_with("num:") => {
                let v = first_number(stem).ok_or_else(|| format!("'{}{}' has no number for {{num}}", stem, ext))?;
                let w: usize = t.strip_prefix("num:").map(|x| x.trim_start_matches('0').parse().unwrap_or(x.len()).min(9)).unwrap_or(1);
                out.push_str(&format!("{:0width$}", v, width = w.max(1)));
            }
            other => return Err(format!("unknown pattern part {{{}}} (use {{n}}, {{n:02}}, {{num}}, {{num:02}}, {{name}}, {{ext}}, {{date}})", other)),
        }
        rest = &rest[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

pub fn bulk_rename(ws: &Workspace, args: &Value) -> Result<Value, String> {
    let (dir, rel) = folder(ws, args)?;
    let dry = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
    let (all, _) = walk(ws, &dir, false)?;
    // which files
    let mut chosen: Vec<&Entry> = match args.get("files").and_then(|v| v.as_array()) {
        Some(list) => {
            let want: Vec<String> = list.iter().filter_map(|x| x.as_str()).map(|s| s.replace('\\', "/").rsplit('/').next().unwrap_or("").to_lowercase()).collect();
            let found: Vec<&Entry> = all.iter().filter(|e| want.contains(&e.path.file_name().unwrap().to_string_lossy().to_lowercase())).collect();
            if found.len() != want.len() {
                let have: HashSet<String> = found.iter().map(|e| e.path.file_name().unwrap().to_string_lossy().to_lowercase()).collect();
                let missing: Vec<&String> = want.iter().filter(|w| !have.contains(*w)).collect();
                return Err(format!("not found in '{}': {:?}", rel, missing));
            }
            found
        }
        None => {
            let m = args.get("match").and_then(|v| v.as_str()).unwrap_or("*");
            all.iter().filter(|e| wildcard(m, &e.path.file_name().unwrap().to_string_lossy())).collect()
        }
    };
    if chosen.is_empty() {
        return Err(format!("no files in '{}' match", rel));
    }
    if chosen.len() > MAX_RENAME {
        return Err(format!("{} files is more than {} at once", chosen.len(), MAX_RENAME));
    }
    match args.get("sort").and_then(|v| v.as_str()).unwrap_or("natural") {
        "date" | "modified" | "oldest" => chosen.sort_by(|a, b| a.modified.cmp(&b.modified).then(natural_cmp(&a.rel, &b.rel))),
        "newest" => chosen.sort_by(|a, b| b.modified.cmp(&a.modified).then(natural_cmp(&a.rel, &b.rel))),
        "name" => chosen.sort_by(|a, b| a.rel.to_lowercase().cmp(&b.rel.to_lowercase())),
        "size" => chosen.sort_by(|a, b| a.size.cmp(&b.size)),
        _ => chosen.sort_by(|a, b| natural_cmp(&a.rel, &b.rel)),
    }
    let start = args.get("start").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
    let pattern = args.get("pattern").and_then(|v| v.as_str());
    let find = args.get("find").and_then(|v| v.as_str()).filter(|f| !f.is_empty());
    let case = args.get("case").and_then(|v| v.as_str());
    if pattern.is_none() && find.is_none() && case.is_none() {
        return Err("say how to rename: 'pattern' (e.g. \"Lecture-{n:02}{ext}\"), or 'find' + 'replace', or 'case' (lower/upper/title)".into());
    }
    // plan
    let mut plan: Vec<(PathBuf, PathBuf, String, String)> = Vec::new(); // from, to, old name, new name
    for (k, e) in chosen.iter().enumerate() {
        let old = e.path.file_name().unwrap().to_string_lossy().to_string();
        let p = Path::new(&old);
        let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        let ext = p.extension().map(|s| format!(".{}", s.to_string_lossy())).unwrap_or_default();
        let mut new = match pattern {
            Some(pt) => {
                // the file keeps its extension unless the pattern sets one
                let pt = if pt.contains("{ext}") || Path::new(pt).extension().is_some() { pt.to_string() } else { format!("{}{{ext}}", pt) };
                fill(&pt, start + k, &stem, &ext, &date_of(e.modified))?
            }
            None => old.clone(),
        };
        if let Some(f) = find {
            let r = args.get("replace").and_then(|v| v.as_str()).unwrap_or("");
            // replace in the name part, never in the extension
            let (s, x) = match Path::new(&new).extension() {
                Some(x) => (new[..new.len() - x.len() - 1].to_string(), format!(".{}", x.to_string_lossy())),
                None => (new.clone(), String::new()),
            };
            new = format!("{}{}", s.replace(f, r), x);
        }
        if let Some(c) = case {
            let (s, x) = match Path::new(&new).extension() {
                Some(x) => (new[..new.len() - x.len() - 1].to_string(), format!(".{}", x.to_string_lossy().to_lowercase())),
                None => (new.clone(), String::new()),
            };
            new = match c {
                "lower" => format!("{}{}", s.to_lowercase(), x),
                "upper" => format!("{}{}", s.to_uppercase(), x),
                "title" => format!("{}{}", title_case(&s), x),
                other => return Err(format!("case '{}' not known (lower, upper, title)", other)),
            };
        }
        let new = new.trim().to_string();
        check_name(&new)?;
        if new != old {
            plan.push((e.path.clone(), dir.join(&new), old, new));
        }
    }
    // no two files may get the same name, and no new name may hit a file that stays
    let mut seen: HashMap<String, String> = HashMap::new();
    for (_, _, old, new) in &plan {
        if let Some(o) = seen.insert(new.to_lowercase(), old.clone()) {
            return Err(format!("'{}' and '{}' would both be named '{}': nothing was renamed", o, old, new));
        }
    }
    let moving: HashSet<String> = plan.iter().map(|(_, _, o, _)| o.to_lowercase()).collect();
    for (_, to, old, new) in &plan {
        if to.exists() && !moving.contains(&new.to_lowercase()) && !old.eq_ignore_ascii_case(new) {
            return Err(format!("'{}' already exists in '{}' and is not being renamed: nothing was renamed", new, rel));
        }
    }
    let changes: Vec<Value> = plan.iter().take(300).map(|(_, _, o, n)| json!({ "from": o, "to": n })).collect();
    let unchanged = chosen.len() - plan.len();
    if dry || plan.is_empty() {
        return Ok(json!({
            "dry_run": dry,
            "folder": rel,
            "would_rename": plan.len(),
            "unchanged": unchanged,
            "changes": changes,
            "note": if plan.is_empty() { "Every file already has that name; nothing to do." } else { "Preview only: nothing was renamed. Call again without dry_run to do it." },
        }));
    }
    // phase 1: to temporary names (so swaps work); phase 2: to the final names; undo on failure
    let tag = format!(".aicw-rename-{}", std::process::id());
    let mut done1: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (i, (from, _, _, _)) in plan.iter().enumerate() {
        let tmp = dir.join(format!("{}{}.tmp", tag, i));
        if let Err(e) = std::fs::rename(from, &tmp) {
            for (a, b) in done1.iter().rev() {
                let _ = std::fs::rename(b, a);
            }
            return Err(format!("could not rename '{}' ({}): nothing was renamed (is it open in another program?)", from.file_name().unwrap().to_string_lossy(), e));
        }
        done1.push((from.clone(), tmp));
    }
    let mut done2: Vec<usize> = Vec::new();
    for (i, (_, to, _, _)) in plan.iter().enumerate() {
        if let Err(e) = std::fs::rename(&done1[i].1, to) {
            for j in done2.iter().rev() {
                let _ = std::fs::rename(&plan[*j].1, &done1[*j].1);
            }
            for (a, b) in done1.iter().rev() {
                let _ = std::fs::rename(b, a);
            }
            return Err(format!("could not rename to '{}' ({}): everything was put back", to.file_name().unwrap().to_string_lossy(), e));
        }
        done2.push(i);
    }
    Ok(json!({ "ok": true, "folder": rel, "renamed": plan.len(), "unchanged": unchanged, "changes": changes }))
}

// ================================================================ organize_files

pub fn organize_files(ws: &Workspace, args: &Value) -> Result<Value, String> {
    let (dir, rel) = folder(ws, args)?;
    let dry = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
    let by = args.get("by").and_then(|v| v.as_str()).unwrap_or("type").to_lowercase();
    if !matches!(by.as_str(), "type" | "extension" | "month" | "year") {
        return Err(format!("by '{}' not known (type, extension, month, year)", by));
    }
    let skip_name = |n: &str| n.starts_with('.') || n.eq_ignore_ascii_case("desktop.ini") || n.eq_ignore_ascii_case("thumbs.db");
    let (files, _) = walk(ws, &dir, false)?;
    let files: Vec<&Entry> = files.iter().filter(|e| !skip_name(&e.path.file_name().unwrap().to_string_lossy())).collect();
    if files.is_empty() {
        return Err(format!("no files directly in '{}' to organize (files already in subfolders are left alone)", rel));
    }
    if files.len() > MAX_ORGANIZE {
        return Err(format!("{} files is more than {} at once", files.len(), MAX_ORGANIZE));
    }
    let mut plan: Vec<(PathBuf, PathBuf, String)> = Vec::new();
    let mut taken: HashSet<String> = HashSet::new();
    let mut buckets: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for e in &files {
        let name = e.path.file_name().unwrap().to_string_lossy().to_string();
        let ext = ext_of(&name);
        let sub = match by.as_str() {
            "type" => category(&ext).to_string(),
            "extension" => if ext.is_empty() { "No extension".into() } else { ext.to_uppercase() },
            "month" => date_of(e.modified).get(..7).unwrap_or("Unknown date").to_string(),
            _ => date_of(e.modified).get(..4).unwrap_or("Unknown date").to_string(),
        };
        let target = free_target(&dir.join(&sub).join(&name), &taken);
        taken.insert(target.to_string_lossy().to_lowercase());
        buckets.entry(sub.clone()).or_default().push(name.clone());
        plan.push((e.path.clone(), target, sub));
    }
    let renamed: Vec<Value> = plan
        .iter()
        .filter(|(f, t, _)| f.file_name() != t.file_name())
        .map(|(f, t, _)| json!({ "from": f.file_name().unwrap().to_string_lossy(), "to": rel_of(ws, t) }))
        .collect();
    let summary: Vec<Value> = buckets.iter().map(|(k, v)| json!({ "folder": k, "files": v.len(), "examples": v.iter().take(6).collect::<Vec<_>>() })).collect();
    if dry {
        return Ok(json!({ "dry_run": true, "folder": rel, "would_move": plan.len(), "into": summary, "renamed_because_taken": renamed, "note": "Preview only: nothing was moved. Call again without dry_run to do it." }));
    }
    let mut moved = 0usize;
    let mut failed: Vec<String> = Vec::new();
    for (from, to, sub) in &plan {
        let sub_dir = dir.join(sub);
        if !sub_dir.exists() {
            if let Err(e) = std::fs::create_dir(&sub_dir) {
                failed.push(format!("{}: {}", sub, e));
                continue;
            }
        }
        match std::fs::rename(from, to) {
            Ok(_) => moved += 1,
            Err(e) => failed.push(format!("{}: {}", from.file_name().unwrap().to_string_lossy(), e)),
        }
    }
    Ok(json!({
        "ok": failed.is_empty(),
        "folder": rel,
        "moved": moved,
        "into": summary,
        "renamed_because_taken": renamed,
        "failed": failed,
        "note": "Files were moved, not deleted; the snapshot taken before can undo this.",
    }))
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_ws(tag: &str) -> (Workspace, PathBuf) {
        let dir = std::env::temp_dir().join(format!("aicw_cleanup_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Workspace::new(dir.to_str().unwrap()).unwrap(), dir)
    }
    fn put(dir: &Path, rel: &str, content: &[u8]) {
        let p = dir.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, content).unwrap();
    }

    #[test]
    fn duplicates_by_content_not_name() {
        let (ws, dir) = tmp_ws("dup");
        put(&dir, "photos/a.jpg", b"same picture bytes");
        put(&dir, "photos/copy of a.jpg", b"same picture bytes");
        put(&dir, "photos/2024/a (1).jpg", b"same picture bytes");
        put(&dir, "photos/b.jpg", b"same size but other"); // same length, different content
        put(&dir, "photos/c.jpg", b"unique");
        put(&dir, "photos/notes.txt", b"same picture bytes"); // same content, other type
        put(&dir, ".aicoworker/x.jpg", b"same picture bytes"); // internal folder: never listed
        let v = find_duplicates(&ws, &json!({"relative_path": "."})).unwrap();
        assert_eq!(v["duplicate_groups"], 1, "{}", v);
        assert_eq!(v["groups"][0]["copies"], 4);
        assert_eq!(v["extra_copies"], 3);
        let all: Vec<String> = std::iter::once(v["groups"][0]["keep"].as_str().unwrap().to_string()).chain(v["groups"][0]["extras"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string())).collect();
        assert!(all.contains(&"photos/2024/a (1).jpg".to_string()) && !all.iter().any(|p| p.contains(".aicoworker")), "{:?}", all);
        // extension filter and no recursion
        let v = find_duplicates(&ws, &json!({"relative_path": "photos", "extensions": ["jpg"], "recursive": false})).unwrap();
        assert_eq!(v["groups"][0]["copies"], 2);
        assert!(find_duplicates(&ws, &json!({"relative_path": "../"})).is_err());
        assert!(find_duplicates(&ws, &json!({"relative_path": "photos/a.jpg"})).unwrap_err().contains("not a folder"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn sizes_by_subfolder_type_and_largest() {
        let (ws, dir) = tmp_ws("sizes");
        put(&dir, "dl/movie.mp4", &vec![0u8; 50_000]);
        put(&dir, "dl/setup.exe", &vec![0u8; 20_000]);
        put(&dir, "dl/old/report.pdf", &vec![0u8; 5_000]);
        put(&dir, "dl/old/pic.png", &vec![0u8; 3_000]);
        let v = folder_sizes(&ws, &json!({"relative_path": "dl", "top": 3})).unwrap();
        assert_eq!(v["files"], 4);
        assert_eq!(v["total_bytes"], 78_000);
        assert_eq!(v["subfolders"][0]["name"], "(files directly in this folder)");
        assert_eq!(v["subfolders"][1], json!({"name": "old/", "size": "8 KB", "bytes": 8000, "files": 2, "percent": 10.3}));
        assert_eq!(v["by_type"][0]["type"], "Videos");
        assert_eq!(v["by_type"][1]["type"], "Installers");
        assert_eq!(v["largest_files"][0]["path"], "dl/movie.mp4");
        assert_eq!(v["largest_files"].as_array().unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rename_with_pattern_natural_order_preview_and_swaps() {
        let (ws, dir) = tmp_ws("ren");
        for n in [1, 2, 10, 3] {
            put(&dir, &format!("lec/ML lec {} intro.pdf", n), format!("lecture {}", n).as_bytes());
        }
        put(&dir, "lec/notes.txt", b"keep me");
        // preview changes nothing
        let v = bulk_rename(&ws, &json!({"relative_path": "lec", "match": "*.pdf", "pattern": "Lecture-{n:02}", "dry_run": true})).unwrap();
        assert_eq!(v["would_rename"], 4);
        assert_eq!(v["changes"][3], json!({"from": "ML lec 10 intro.pdf", "to": "Lecture-04.pdf"}), "natural order: 10 after 3");
        assert!(dir.join("lec/ML lec 1 intro.pdf").exists());
        // do it
        bulk_rename(&ws, &json!({"relative_path": "lec", "match": "*.pdf", "pattern": "Lecture-{n:02}"})).unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("lec/Lecture-04.pdf")).unwrap(), "lecture 10");
        assert_eq!(std::fs::read_to_string(dir.join("lec/Lecture-03.pdf")).unwrap(), "lecture 3");
        assert_eq!(std::fs::read_to_string(dir.join("lec/notes.txt")).unwrap(), "keep me");
        // a swap (a↔b) works through temporary names
        put(&dir, "sw/a.txt", b"A");
        put(&dir, "sw/b.txt", b"B");
        bulk_rename(&ws, &json!({"relative_path": "sw", "files": ["a.txt", "b.txt"], "sort": "name", "pattern": "{n}", "start": 1})).unwrap();
        bulk_rename(&ws, &json!({"relative_path": "sw", "files": ["1.txt", "2.txt"], "sort": "name", "pattern": "x{n}", "start": 1})).unwrap();
        bulk_rename(&ws, &json!({"relative_path": "sw", "files": ["x1.txt", "x2.txt"], "sort": "name", "find": "x1", "replace": "x2"})).unwrap_err(); // collides with x2.txt staying
        assert_eq!(std::fs::read_to_string(dir.join("sw/x1.txt")).unwrap(), "A", "refused = nothing renamed");
        // a real swap: x2 (smaller) becomes x1 and x1 becomes x2, in one call
        std::fs::write(dir.join("sw/x1.txt"), b"AA").unwrap();
        let v = bulk_rename(&ws, &json!({"relative_path": "sw", "match": "x*.txt", "sort": "size", "pattern": "x{n}"})).unwrap();
        assert_eq!(v["renamed"], 2, "{}", v);
        assert_eq!(std::fs::read_to_string(dir.join("sw/x1.txt")).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(dir.join("sw/x2.txt")).unwrap(), "AA");
        assert_eq!(std::fs::read_dir(dir.join("sw")).unwrap().count(), 2, "no temporary files left");
        // find/replace and case never touch the extension
        put(&dir, "c/My Holiday Photo.JPG", b"p");
        bulk_rename(&ws, &json!({"relative_path": "c", "find": " ", "replace": "_", "case": "lower"})).unwrap();
        assert!(dir.join("c/my_holiday_photo.jpg").exists());
        // two files to one name, bad characters, reserved names: refused
        put(&dir, "d/a1.txt", b"1");
        put(&dir, "d/a2.txt", b"2");
        assert!(bulk_rename(&ws, &json!({"relative_path": "d", "pattern": "same"})).unwrap_err().contains("would both be named"));
        assert!(bulk_rename(&ws, &json!({"relative_path": "d", "pattern": "a:{n}"})).unwrap_err().contains("character"));
        assert!(bulk_rename(&ws, &json!({"relative_path": "d", "files": ["a1.txt"], "pattern": "CON"})).unwrap_err().contains("reserved"));
        assert!(bulk_rename(&ws, &json!({"relative_path": "d", "pattern": "{x}"})).unwrap_err().contains("unknown pattern"));
        assert!(dir.join("d/a1.txt").exists() && dir.join("d/a2.txt").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn organize_by_type_preview_and_no_overwrite() {
        let (ws, dir) = tmp_ws("org");
        put(&dir, "dl/photo.jpg", b"1");
        put(&dir, "dl/cv.pdf", b"2");
        put(&dir, "dl/setup.exe", b"3");
        put(&dir, "dl/song.mp3", b"4");
        put(&dir, "dl/Documents/cv.pdf", b"older cv"); // already there: must not be overwritten
        put(&dir, "dl/desktop.ini", b"x");
        let v = organize_files(&ws, &json!({"relative_path": "dl", "dry_run": true})).unwrap();
        assert_eq!(v["would_move"], 4);
        assert!(dir.join("dl/photo.jpg").exists(), "preview moves nothing");
        let v = organize_files(&ws, &json!({"relative_path": "dl"})).unwrap();
        assert_eq!(v["moved"], 4, "{}", v);
        assert!(dir.join("dl/Pictures/photo.jpg").exists() && dir.join("dl/Installers/setup.exe").exists() && dir.join("dl/Music/song.mp3").exists());
        assert_eq!(std::fs::read_to_string(dir.join("dl/Documents/cv.pdf")).unwrap(), "older cv");
        assert_eq!(std::fs::read_to_string(dir.join("dl/Documents/cv (1).pdf")).unwrap(), "2");
        assert!(dir.join("dl/desktop.ini").exists(), "system files are left alone");
        assert!(organize_files(&ws, &json!({"relative_path": "dl", "by": "colour"})).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn helpers() {
        assert_eq!(natural_cmp("lec 2", "lec 10"), std::cmp::Ordering::Less);
        assert_eq!(natural_cmp("a01", "a1"), std::cmp::Ordering::Equal);
        assert!(wildcard("*.PDF", "notes.pdf") && !wildcard("*.pdf", "pdf.txt") && wildcard("img_??.jpg", "IMG_07.jpg"));
        assert_eq!(fill("Lecture-{n:02}{ext}", 7, "x", ".pdf", "").unwrap(), "Lecture-07.pdf");
        assert_eq!(fill("Lecture-{num:02}{ext}", 3, "ML lec 10 final", ".pdf", "").unwrap(), "Lecture-10.pdf", "{{num}} = the number in the old name");
        assert!(fill("L{num}", 1, "notes", "", "").unwrap_err().contains("no number"));
        assert_eq!(fill("{date} {name}{ext}", 1, "scan", ".png", "2026-12-01").unwrap(), "2026-12-01 scan.png");
        assert_eq!(human(1536), "2 KB");
        assert_eq!(title_case("my holiday-photo"), "My Holiday-Photo");
    }
}

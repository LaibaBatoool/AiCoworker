//! pdf_tools — more PDF tools on top of lopdf (no LibreOffice needed):
//!
//!  - create_pdf        notes/markdown/text -> a clean PDF (headings, lists,
//!                      tables, code, quotes, page numbers)
//!  - stamp_pdf         page numbers ("Page 3 of 10") and/or a diagonal
//!                      watermark ("DRAFT", "CONFIDENTIAL") on a COPY
//!  - rotate_pdf_pages  turn chosen pages 90/180/270 degrees (copy)
//!  - split_pdf         one PDF -> several files (every N pages or by ranges)
//!  - compress_pdf      smaller copy: compressed streams/objects and,
//!                      unless "lossless", re-encoded big JPEG photos
//!
//! Same safety rules as merge/extract: workspace paths only, .pdf only,
//! outputs are always NEW files (the original is never changed), encrypted
//! PDFs are refused, and a failed multi-file write removes what it made.
//!
//! Text uses the 14 standard PDF fonts (Helvetica/Courier, WinAnsi), so
//! nothing is embedded and every reader can show it. Characters outside
//! Western European text (e.g. Urdu, Chinese, emoji) can't be drawn with
//! them; they become "?" and the result says how many were replaced.

use crate::tools::pdf_pages::{load_pdf, page_with_inherited, parse_pages, prepare_output, require_pdf, save, MAX_OUTPUT_PAGES};
use crate::workspace::Workspace;
use lopdf::content::{Content, Operation};
use lopdf::{dictionary, Dictionary, Document, Object, ObjectId, Stream, StringFormat};
use serde::Serialize;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_CONTENT_CHARS: usize = 2_000_000;
const MAX_CREATED_PAGES: usize = 1000;
const MAX_SPLIT_FILES: usize = 500;

// =====================================================================
// fonts, encoding, widths
// =====================================================================

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Style {
    Regular,
    Bold,
    Italic,
    BoldItalic,
    Mono,
}

impl Style {
    fn key(self) -> &'static str {
        match self {
            Style::Regular => "F1",
            Style::Bold => "F2",
            Style::Italic => "F3",
            Style::BoldItalic => "F4",
            Style::Mono => "F5",
        }
    }
    fn base_font(self) -> &'static str {
        match self {
            Style::Regular => "Helvetica",
            Style::Bold => "Helvetica-Bold",
            Style::Italic => "Helvetica-Oblique",
            Style::BoldItalic => "Helvetica-BoldOblique",
            Style::Mono => "Courier",
        }
    }
    fn bold(self) -> bool {
        matches!(self, Style::Bold | Style::BoldItalic)
    }
    fn with_bold(self) -> Style {
        match self {
            Style::Regular => Style::Bold,
            Style::Italic => Style::BoldItalic,
            s => s,
        }
    }
    fn with_italic(self) -> Style {
        match self {
            Style::Regular => Style::Italic,
            Style::Bold => Style::BoldItalic,
            s => s,
        }
    }
}

/// Helvetica advance widths (1/1000 em) for bytes 32..=126.
const HELV: [u16; 95] = [
    278, 278, 355, 556, 556, 889, 667, 191, 333, 333, 389, 584, 278, 333, 278, 278, // ' '../
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 278, 278, 584, 584, 584, 556, // 0..?
    1015, 667, 667, 722, 722, 667, 611, 778, 722, 278, 500, 667, 556, 833, 722, 778, // @..O
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 278, 278, 278, 469, 556, // P.._
    333, 556, 556, 500, 556, 556, 278, 556, 556, 222, 222, 500, 222, 833, 556, 556, // `..o
    556, 556, 333, 500, 278, 556, 500, 722, 500, 500, 500, 334, 260, 334, 584, // p..~
];
/// Helvetica-Bold advance widths for bytes 32..=126.
const HELV_BOLD: [u16; 95] = [
    278, 333, 474, 556, 556, 889, 722, 238, 333, 333, 389, 584, 278, 333, 278, 278, //
    556, 556, 556, 556, 556, 556, 556, 556, 556, 556, 333, 333, 584, 584, 584, 611, //
    975, 722, 722, 722, 722, 667, 611, 778, 722, 278, 556, 722, 611, 833, 722, 778, //
    667, 778, 722, 667, 611, 722, 667, 944, 667, 667, 611, 333, 278, 333, 584, 556, //
    333, 556, 611, 556, 611, 556, 333, 611, 611, 278, 278, 556, 278, 889, 611, 611, //
    611, 611, 389, 556, 333, 611, 556, 778, 556, 556, 500, 389, 280, 389, 584, //
];

fn char_width(style: Style, b: u8) -> u16 {
    if style == Style::Mono {
        return 600;
    }
    let bold = style.bold();
    let table = if bold { &HELV_BOLD } else { &HELV };
    match b {
        32..=126 => table[(b - 32) as usize],
        // accented capitals/lowercase: use the plain letter's width
        192..=255 => {
            const BASE: &[u8; 64] = b"AAAAAA#CEEEEIIIIDNOOOOOxOUUUUYPsaaaaaa#ceeeeiiiidnooooo/ouuuuypy";
            match BASE[(b - 192) as usize] {
                b'#' => if b < 224 { 1000 } else if bold { 889 } else { 889 },
                b'x' | b'/' => 584,
                c => table[(c - 32) as usize],
            }
        }
        133 | 137 | 140 | 151 | 153 => 1000,
        145 | 146 | 130 => if bold { 278 } else { 222 },
        147 | 148 | 132 => if bold { 500 } else { 333 },
        149 => 350,
        139 | 155 | 136 | 152 => 333,
        156 => 944,
        160 => 278,
        169 | 174 => 737,
        176 => 400,
        188..=190 => 834,
        166 => 260,
        _ => 556,
    }
}

fn text_width(style: Style, bytes: &[u8], size: f32) -> f32 {
    bytes.iter().map(|&b| char_width(style, b) as f32).sum::<f32>() * size / 1000.0
}

/// Unicode -> WinAnsi bytes. Unknown characters become '?' and are counted.
fn to_winansi(s: &str, replaced: &mut usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let code = c as u32;
        match c {
            '\n' => out.push(b'\n'),
            '\t' => out.extend_from_slice(b"    "),
            ' '..='~' => out.push(code as u8),
            '\u{a0}'..='\u{ff}' => out.push(code as u8),
            '\r' | '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{feff}' => {}
            c if c.is_control() => {}
            '\u{2009}' | '\u{200a}' | '\u{202f}' | '\u{2002}' | '\u{2003}' => out.push(b' '),
            '\u{2010}' | '\u{2011}' | '\u{2212}' => out.push(b'-'),
            '\u{2192}' => out.extend_from_slice(b"->"),
            '\u{2190}' => out.extend_from_slice(b"<-"),
            '\u{2194}' => out.extend_from_slice(b"<->"),
            '\u{21d2}' => out.extend_from_slice(b"=>"),
            '\u{2264}' => out.extend_from_slice(b"<="),
            '\u{2265}' => out.extend_from_slice(b">="),
            '\u{2260}' => out.extend_from_slice(b"!="),
            '\u{2248}' => out.push(b'~'),
            '\u{2713}' | '\u{2714}' | '\u{2705}' => out.extend_from_slice(b"[x]"),
            '\u{2717}' | '\u{2718}' | '\u{274c}' => out.push(b'x'),
            '\u{25cf}' | '\u{25aa}' | '\u{25e6}' | '\u{2023}' | '\u{2043}' => out.push(149),
            _ => {
                let b = match c {
                    '€' => 128, '‚' => 130, 'ƒ' => 131, '„' => 132, '…' => 133, '†' => 134, '‡' => 135,
                    'ˆ' => 136, '‰' => 137, 'Š' => 138, '‹' => 139, 'Œ' => 140, 'Ž' => 142,
                    '‘' => 145, '’' => 146, '“' => 147, '”' => 148, '•' => 149, '–' => 150, '—' => 151,
                    '˜' => 152, '™' => 153, 'š' => 154, '›' => 155, 'œ' => 156, 'ž' => 158, 'Ÿ' => 159,
                    _ => 0,
                };
                if b == 0 {
                    *replaced += 1;
                    out.push(b'?');
                } else {
                    out.push(b);
                }
            }
        }
    }
    out
}

fn pdf_string(bytes: Vec<u8>) -> Object {
    Object::String(bytes, StringFormat::Literal)
}

fn op(name: &str, args: Vec<Object>) -> Operation {
    Operation::new(name, args)
}

fn f(v: f32) -> Object {
    Object::Real((v * 100.0).round() / 100.0)
}

fn standard_font(doc: &mut Document, base: &str) -> ObjectId {
    let mut d = dictionary! { "Type" => "Font", "Subtype" => "Type1", "BaseFont" => base };
    if base != "Symbol" && base != "ZapfDingbats" {
        d.set("Encoding", "WinAnsiEncoding");
    }
    doc.add_object(d)
}

fn content_stream(ops: Vec<Operation>) -> Result<Stream, String> {
    let bytes = Content { operations: ops }.encode().map_err(|e| format!("Could not build page content: {}", e))?;
    let mut s = Stream::new(dictionary! {}, bytes);
    let _ = s.compress();
    Ok(s)
}

// =====================================================================
// create_pdf: markdown-ish notes -> blocks
// =====================================================================

#[derive(Clone, Debug)]
struct Run {
    style: Style,
    text: String,
}

#[derive(Debug)]
enum Block {
    Heading(u8, Vec<Run>),
    Para(Vec<Run>),
    Item { level: u8, marker: String, runs: Vec<Run> },
    Quote(Vec<Run>),
    Code(Vec<String>),
    Table { header: Option<Vec<Vec<Run>>>, rows: Vec<Vec<Vec<Run>>> },
    Rule,
    PageBreak,
}

fn push_run(out: &mut Vec<Run>, style: Style, text: &str) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.text.push_str(text);
            return;
        }
    }
    out.push(Run { style, text: text.to_string() });
}

/// Inline markdown: **bold**, __bold__, *italic*, `code`, [text](url),
/// ![alt](src), backslash escapes. Unmatched markers stay as literal text.
fn parse_inline(s: &str, base: Style) -> Vec<Run> {
    let mut out = Vec::new();
    inline_into(s, base, &mut out, 0);
    out
}

fn inline_into(s: &str, base: Style, out: &mut Vec<Run>, depth: u8) {
    let chars: Vec<char> = s.chars().collect();
    let mut buf = String::new();
    let mut i = 0;
    let find = |from: usize, pat: &[char]| -> Option<usize> {
        let n = pat.len();
        let mut j = from;
        while j + n <= chars.len() {
            if chars[j] == '\\' {
                j += 2;
                continue;
            }
            if chars[j..j + n] == *pat {
                return Some(j);
            }
            j += 1;
        }
        None
    };
    while i < chars.len() {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '\\' && next.map_or(false, |n| n.is_ascii_punctuation()) {
            buf.push(next.unwrap());
            i += 2;
            continue;
        }
        if c == '`' && base != Style::Mono {
            if let Some(end) = find(i + 1, &['`']) {
                push_run(out, base, &buf);
                buf.clear();
                let code: String = chars[i + 1..end].iter().collect();
                push_run(out, Style::Mono, &code);
                i = end + 1;
                continue;
            }
        }
        if depth < 4 && (c == '*' || c == '_') && next == Some(c) {
            let pat = [c, c];
            if let Some(end) = find(i + 2, &pat) {
                if end > i + 2 && !chars[i + 2].is_whitespace() {
                    push_run(out, base, &buf);
                    buf.clear();
                    let inner: String = chars[i + 2..end].iter().collect();
                    inline_into(&inner, base.with_bold(), out, depth + 1);
                    i = end + 2;
                    continue;
                }
            }
        }
        if depth < 4 && c == '*' && next.map_or(false, |n| !n.is_whitespace() && n != '*') {
            let mut j = i + 1;
            let mut end = None;
            while let Some(e) = find(j, &['*']) {
                // a closing star: not preceded by a space and not part of "**"
                if !chars[e - 1].is_whitespace() && chars.get(e + 1) != Some(&'*') {
                    end = Some(e);
                    break;
                }
                j = e + 1;
            }
            if let Some(end) = end {
                push_run(out, base, &buf);
                buf.clear();
                let inner: String = chars[i + 1..end].iter().collect();
                inline_into(&inner, base.with_italic(), out, depth + 1);
                i = end + 1;
                continue;
            }
        }
        if (c == '[' || (c == '!' && next == Some('['))) && base != Style::Mono {
            let start = if c == '!' { i + 1 } else { i };
            if let Some(close) = find(start + 1, &[']']) {
                if chars.get(close + 1) == Some(&'(') {
                    if let Some(paren) = find(close + 2, &[')']) {
                        let label: String = chars[start + 1..close].iter().collect();
                        let url: String = chars[close + 2..paren].iter().collect();
                        push_run(out, base, &buf);
                        buf.clear();
                        if c == '!' {
                            push_run(out, base.with_italic(), &format!("[image: {}]", if label.is_empty() { url.as_str() } else { label.as_str() }));
                        } else {
                            inline_into(&label, base, out, depth + 1);
                            let url = url.trim();
                            if !url.is_empty() && url != label.trim() && !url.starts_with('#') {
                                push_run(out, base, &format!(" ({})", url));
                            }
                        }
                        i = paren + 1;
                        continue;
                    }
                }
            }
        }
        buf.push(c);
        i += 1;
    }
    push_run(out, base, &buf);
}

fn is_rule(t: &str) -> bool {
    let t: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    t.len() >= 3 && (t.chars().all(|c| c == '-') || t.chars().all(|c| c == '*') || t.chars().all(|c| c == '_'))
}

fn split_cells(line: &str) -> Vec<String> {
    let t = line.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    let mut cells = vec![String::new()];
    let mut esc = false;
    for c in t.chars() {
        if esc {
            cells.last_mut().unwrap().push(c);
            esc = false;
        } else if c == '\\' {
            esc = true;
        } else if c == '|' {
            cells.push(String::new());
        } else {
            cells.last_mut().unwrap().push(c);
        }
    }
    cells.into_iter().map(|c| c.trim().to_string()).collect()
}

fn is_table_sep(line: &str) -> bool {
    let cells = split_cells(line);
    !cells.is_empty() && cells.iter().all(|c| !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':') && c.contains('-'))
}

fn list_item(line: &str) -> Option<(u8, String, String)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    let level = (indent / 2).min(3) as u8;
    for m in ["- ", "* ", "+ "] {
        if let Some(rest) = t.strip_prefix(m) {
            let rest = rest.trim_start();
            if let Some(r) = rest.strip_prefix("[ ] ") {
                return Some((level, "[  ]".into(), r.to_string()));
            }
            if let Some(r) = rest.strip_prefix("[x] ").or_else(|| rest.strip_prefix("[X] ")) {
                return Some((level, "[x]".into(), r.to_string()));
            }
            return Some((level, "\u{2022}".into(), rest.to_string()));
        }
    }
    let digits: String = t.chars().take_while(|c| c.is_ascii_digit()).collect();
    if !digits.is_empty() && digits.len() <= 4 {
        let rest = &t[digits.len()..];
        if let Some(r) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return Some((level, format!("{}.", digits), r.trim_start().to_string()));
        }
    }
    None
}

fn parse_markdown(text: &str) -> Vec<Block> {
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = Vec::new();
    let mut para: Vec<String> = Vec::new();
    let flush = |para: &mut Vec<String>, blocks: &mut Vec<Block>| {
        if !para.is_empty() {
            blocks.push(Block::Para(parse_inline(&para.join(" "), Style::Regular)));
            para.clear();
        }
    };
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            flush(&mut para, &mut blocks);
            let fence = &t[..3];
            let mut code = Vec::new();
            i += 1;
            while i < lines.len() && !lines[i].trim_start().starts_with(fence) {
                code.push(lines[i].trim_end().to_string());
                i += 1;
            }
            blocks.push(Block::Code(code));
            i += 1;
            continue;
        }
        if t.is_empty() {
            flush(&mut para, &mut blocks);
            i += 1;
            continue;
        }
        if t == "\\newpage" || t == "\\pagebreak" {
            flush(&mut para, &mut blocks);
            blocks.push(Block::PageBreak);
            i += 1;
            continue;
        }
        let hashes = t.chars().take_while(|&c| c == '#').count();
        if (1..=6).contains(&hashes) && t[hashes..].starts_with(' ') {
            flush(&mut para, &mut blocks);
            let title = t[hashes..].trim().trim_end_matches('#').trim();
            blocks.push(Block::Heading(hashes as u8, parse_inline(title, Style::Bold)));
            i += 1;
            continue;
        }
        if is_rule(t) && para.is_empty() {
            blocks.push(Block::Rule);
            i += 1;
            continue;
        }
        if t.starts_with('|') && t[1..].contains('|') {
            flush(&mut para, &mut blocks);
            let mut raw = Vec::new();
            while i < lines.len() && lines[i].trim().starts_with('|') {
                raw.push(lines[i]);
                i += 1;
            }
            let (header, body) = if raw.len() >= 2 && is_table_sep(raw[1]) {
                (Some(raw[0]), raw[2..].to_vec())
            } else {
                (None, raw.into_iter().filter(|l| !is_table_sep(l)).collect())
            };
            let cells = |l: &str, st: Style| split_cells(l).iter().map(|c| parse_inline(c, st)).collect::<Vec<_>>();
            blocks.push(Block::Table {
                header: header.map(|h| cells(h, Style::Bold)),
                rows: body.iter().map(|l| cells(l, Style::Regular)).collect(),
            });
            continue;
        }
        if let Some((level, marker, rest)) = list_item(line) {
            flush(&mut para, &mut blocks);
            let mut text = rest;
            i += 1;
            // lazy continuation lines (indented text that isn't a new item)
            while i < lines.len() {
                let l = lines[i];
                if l.trim().is_empty() || list_item(l).is_some() || !l.starts_with(' ') {
                    break;
                }
                text.push(' ');
                text.push_str(l.trim());
                i += 1;
            }
            blocks.push(Block::Item { level, marker, runs: parse_inline(&text, Style::Regular) });
            continue;
        }
        if let Some(q) = t.strip_prefix('>') {
            flush(&mut para, &mut blocks);
            let mut text = q.trim().to_string();
            i += 1;
            while i < lines.len() {
                let Some(q) = lines[i].trim().strip_prefix('>') else { break };
                text.push(' ');
                text.push_str(q.trim());
                i += 1;
            }
            blocks.push(Block::Quote(parse_inline(&text, Style::Italic)));
            continue;
        }
        para.push(t.to_string());
        i += 1;
    }
    flush(&mut para, &mut blocks);
    blocks
}

/// Plain text: every line kept as written (no markdown), blank lines = gaps.
fn parse_plain(text: &str) -> Vec<Block> {
    let mut blocks = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for line in text.lines().chain(std::iter::once("")) {
        if line.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(Block::Para(vec![Run { style: Style::Regular, text: cur.join("\n") }]));
                cur.clear();
            }
        } else {
            cur.push(line.trim_end());
        }
    }
    blocks
}

// =====================================================================
// create_pdf: layout
// =====================================================================

struct Piece {
    style: Style,
    bytes: Vec<u8>,
}
struct Word {
    pieces: Vec<Piece>,
    space_before: bool,
}
enum Tok {
    Word(Word),
    Break,
}

fn tokenize(runs: &[Run], replaced: &mut usize) -> Vec<Tok> {
    let mut toks = Vec::new();
    let mut cur: Option<Word> = None;
    let mut space = false;
    for r in runs {
        for b in to_winansi(&r.text, replaced) {
            match b {
                b' ' => {
                    if let Some(w) = cur.take() {
                        toks.push(Tok::Word(w));
                    }
                    space = true;
                }
                b'\n' => {
                    if let Some(w) = cur.take() {
                        toks.push(Tok::Word(w));
                    }
                    toks.push(Tok::Break);
                    space = false;
                }
                _ => {
                    let w = cur.get_or_insert_with(|| {
                        let w = Word { pieces: vec![], space_before: space };
                        space = false;
                        w
                    });
                    match w.pieces.last_mut() {
                        Some(p) if p.style == r.style => p.bytes.push(b),
                        _ => w.pieces.push(Piece { style: r.style, bytes: vec![b] }),
                    }
                }
            }
        }
    }
    if let Some(w) = cur.take() {
        toks.push(Tok::Word(w));
    }
    toks
}

type Line = Vec<Piece>;

fn wrap(runs: &[Run], max: f32, size: f32, replaced: &mut usize) -> Vec<Line> {
    let mut lines: Vec<Line> = Vec::new();
    let mut cur: Line = Vec::new();
    let mut cur_w = 0.0f32;
    let push_piece = |line: &mut Line, style: Style, bytes: &[u8]| match line.last_mut() {
        Some(p) if p.style == style => p.bytes.extend_from_slice(bytes),
        _ => line.push(Piece { style, bytes: bytes.to_vec() }),
    };
    for tok in tokenize(runs, replaced) {
        let w = match tok {
            Tok::Break => {
                lines.push(std::mem::take(&mut cur));
                cur_w = 0.0;
                continue;
            }
            Tok::Word(w) => w,
        };
        let first_style = w.pieces[0].style;
        let space_w = if !cur.is_empty() && w.space_before { text_width(first_style, b" ", size) } else { 0.0 };
        let word_w: f32 = w.pieces.iter().map(|p| text_width(p.style, &p.bytes, size)).sum();
        if !cur.is_empty() && cur_w + space_w + word_w > max {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0.0;
        }
        if !cur.is_empty() && w.space_before {
            push_piece(&mut cur, first_style, b" ");
            cur_w += space_w;
        }
        if word_w <= max - cur_w {
            for p in &w.pieces {
                push_piece(&mut cur, p.style, &p.bytes);
            }
            cur_w += word_w;
        } else {
            // a word longer than the line (URL, hash...): break it by characters
            for p in &w.pieces {
                for &b in &p.bytes {
                    let cw = char_width(p.style, b) as f32 * size / 1000.0;
                    if cur_w + cw > max && !cur.is_empty() {
                        lines.push(std::mem::take(&mut cur));
                        cur_w = 0.0;
                    }
                    push_piece(&mut cur, p.style, &[b]);
                    cur_w += cw;
                }
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

const INK: [f32; 3] = [0.11, 0.11, 0.14];
const ACCENT: [f32; 3] = [0.29, 0.22, 0.62];
const MUTED: [f32; 3] = [0.45, 0.45, 0.50];

struct Layout {
    w: f32,
    h: f32,
    margin: f32,
    top: f32,
    bottom: f32,
    pages: Vec<Vec<Operation>>,
    y: f32,
    replaced: usize,
}

impl Layout {
    fn new(w: f32, h: f32) -> Self {
        let mut l = Layout { w, h, margin: 56.0, top: 60.0, bottom: 64.0, pages: vec![], y: 0.0, replaced: 0 };
        l.new_page();
        l
    }
    fn ops(&mut self) -> &mut Vec<Operation> {
        self.pages.last_mut().unwrap()
    }
    fn new_page(&mut self) {
        self.pages.push(Vec::new());
        self.y = self.h - self.top;
    }
    fn at_top(&self) -> bool {
        (self.y - (self.h - self.top)).abs() < 0.5
    }
    fn content_w(&self) -> f32 {
        self.w - 2.0 * self.margin
    }
    fn ensure(&mut self, need: f32) {
        if self.y - need < self.bottom && !self.at_top() {
            self.new_page();
        }
    }
    fn gap(&mut self, g: f32) {
        if !self.at_top() {
            self.y -= g;
        }
    }
    fn draw_line(&mut self, line: &Line, x: f32, baseline: f32, size: f32, color: [f32; 3]) {
        if line.is_empty() {
            return;
        }
        let mut ops = vec![
            op("BT", vec![]),
            op("rg", vec![f(color[0]), f(color[1]), f(color[2])]),
            op("Td", vec![f(x), f(baseline)]),
        ];
        let mut cur: Option<Style> = None;
        for p in line {
            if cur != Some(p.style) {
                ops.push(op("Tf", vec![Object::Name(p.style.key().as_bytes().to_vec()), f(size)]));
                cur = Some(p.style);
            }
            ops.push(op("Tj", vec![pdf_string(p.bytes.clone())]));
        }
        ops.push(op("ET", vec![]));
        self.ops().extend(ops);
    }
    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, fill: Option<[f32; 3]>, stroke: Option<([f32; 3], f32)>) {
        let mut ops = vec![op("q", vec![])];
        if let Some(c) = fill {
            ops.push(op("rg", vec![f(c[0]), f(c[1]), f(c[2])]));
        }
        if let Some((c, lw)) = stroke {
            ops.push(op("RG", vec![f(c[0]), f(c[1]), f(c[2])]));
            ops.push(op("w", vec![f(lw)]));
        }
        ops.push(op("re", vec![f(x), f(y), f(w), f(h)]));
        ops.push(op(match (fill.is_some(), stroke.is_some()) { (true, true) => "B", (true, false) => "f", _ => "S" }, vec![]));
        ops.push(op("Q", vec![]));
        self.ops().extend(ops);
    }
    fn hline(&mut self, x1: f32, x2: f32, y: f32, color: [f32; 3], lw: f32) {
        let ops = vec![
            op("q", vec![]),
            op("RG", vec![f(color[0]), f(color[1]), f(color[2])]),
            op("w", vec![f(lw)]),
            op("m", vec![f(x1), f(y)]),
            op("l", vec![f(x2), f(y)]),
            op("S", vec![]),
            op("Q", vec![]),
        ];
        self.ops().extend(ops);
    }

    /// Wrapped text block; lines flow onto new pages as needed.
    fn text(&mut self, runs: &[Run], x: f32, width: f32, size: f32, color: [f32; 3]) {
        let lead = size * 1.38;
        let lines = wrap(runs, width, size, &mut self.replaced);
        for line in &lines {
            self.ensure(lead);
            self.y -= lead;
            self.draw_line(line, x, self.y + (lead - size) * 0.5 + size * 0.22, size, color);
        }
    }

    fn block(&mut self, b: &Block, base: f32) {
        let m = self.margin;
        let cw = self.content_w();
        match b {
            Block::Heading(level, runs) => {
                let size = match level { 1 => base * 1.85, 2 => base * 1.45, 3 => base * 1.2, _ => base * 1.05 };
                let lead = size * 1.38;
                self.gap(if *level <= 2 { size * 0.9 } else { size * 0.7 });
                // keep a heading with at least two lines of what follows
                self.ensure(lead + base * 3.0);
                let color = if *level <= 2 { ACCENT } else { INK };
                self.text(runs, m, cw, size, color);
                if *level == 1 {
                    self.y -= 4.0;
                    self.hline(m, m + cw, self.y, [0.80, 0.78, 0.90], 0.8);
                }
                self.y -= size * 0.25;
            }
            Block::Para(runs) => {
                self.text(runs, m, cw, base, INK);
                self.y -= base * 0.6;
            }
            Block::Quote(runs) => {
                let top = self.y;
                let page = self.pages.len();
                self.text(runs, m + 16.0, cw - 16.0, base, [0.30, 0.30, 0.36]);
                if page == self.pages.len() {
                    let bottom = self.y;
                    self.rect(m + 2.0, bottom + 1.0, 3.0, top - bottom - 2.0, Some([0.75, 0.72, 0.88]), None);
                }
                self.y -= base * 0.6;
            }
            Block::Item { level, marker, runs } => {
                let indent = 6.0 + *level as f32 * 18.0;
                let mut mk = 0usize;
                let marker_bytes = to_winansi(marker, &mut mk);
                let mw = text_width(Style::Regular, &marker_bytes, base);
                let text_x = m + indent + mw.max(text_width(Style::Regular, b"0.", base)) + 7.0;
                let lead = base * 1.38;
                self.ensure(lead);
                let first_baseline = self.y - lead + (lead - base) * 0.5 + base * 0.22;
                self.draw_line(&vec![Piece { style: Style::Regular, bytes: marker_bytes }], m + indent, first_baseline, base, if marker == "\u{2022}" { ACCENT } else { INK });
                self.text(runs, text_x, m + cw - text_x, base, INK);
                self.y -= base * 0.25;
            }
            Block::Code(lines) => {
                let size = base * 0.86;
                let lead = size * 1.4;
                let max_chars = ((cw - 16.0) / (size * 0.6)).floor().max(10.0) as usize;
                let mut wrapped: Vec<Vec<u8>> = Vec::new();
                for l in lines {
                    let bytes = to_winansi(l, &mut self.replaced);
                    if bytes.is_empty() {
                        wrapped.push(vec![]);
                    }
                    for chunk in bytes.chunks(max_chars) {
                        wrapped.push(chunk.to_vec());
                    }
                }
                self.gap(2.0);
                let mut i = 0;
                while i < wrapped.len() {
                    self.ensure(lead + 8.0);
                    let fit = (((self.y - self.bottom - 8.0) / lead).floor() as usize).max(1);
                    let part = &wrapped[i..(i + fit).min(wrapped.len())];
                    let h = part.len() as f32 * lead + 8.0;
                    self.rect(m, self.y - h, cw, h, Some([0.955, 0.95, 0.975]), Some(([0.86, 0.85, 0.92], 0.5)));
                    let mut yy = self.y - 4.0;
                    for l in part {
                        yy -= lead;
                        self.draw_line(&vec![Piece { style: Style::Mono, bytes: l.clone() }], m + 8.0, yy + (lead - size) * 0.5 + size * 0.22, size, [0.15, 0.15, 0.25]);
                    }
                    self.y -= h;
                    i += part.len();
                }
                self.y -= base * 0.7;
            }
            Block::Rule => {
                self.gap(base * 0.4);
                self.ensure(base);
                self.hline(m, m + cw, self.y - base * 0.4, [0.78, 0.78, 0.84], 0.7);
                self.y -= base * 1.0;
            }
            Block::PageBreak => {
                if !self.at_top() {
                    self.new_page();
                }
            }
            Block::Table { header, rows } => self.table(header.as_ref(), rows, base),
        }
    }

    fn table(&mut self, header: Option<&Vec<Vec<Run>>>, rows: &[Vec<Vec<Run>>], base: f32) {
        let size = base * 0.9;
        let lead = size * 1.35;
        let pad = 5.0;
        let ncols = header.map(|h| h.len()).into_iter().chain(rows.iter().map(|r| r.len())).max().unwrap_or(0);
        if ncols == 0 {
            return;
        }
        let cw = self.content_w();
        let m = self.margin;
        // natural (one-line) and minimum (longest word) widths per column
        let mut natural = vec![0.0f32; ncols];
        let mut minimum = vec![0.0f32; ncols];
        let mut scratch = 0usize;
        for row in header.into_iter().chain(rows.iter()) {
            for (c, cell) in row.iter().enumerate() {
                let mut nat = 0.0;
                for tok in tokenize(cell, &mut scratch) {
                    if let Tok::Word(w) = tok {
                        let ww: f32 = w.pieces.iter().map(|p| text_width(p.style, &p.bytes, size)).sum();
                        nat += ww + if w.space_before { size * 0.278 } else { 0.0 };
                        minimum[c] = minimum[c].max(ww);
                    }
                }
                natural[c] = natural[c].max(nat);
            }
        }
        let avail = cw - 2.0 * pad * ncols as f32;
        let cap = avail / ncols as f32;
        let minimum: Vec<f32> = minimum.iter().map(|&v| v.min(cap.max(30.0)).max(18.0)).collect();
        let natural: Vec<f32> = natural.iter().zip(&minimum).map(|(&n, &mn)| n.max(mn)).collect();
        let total_nat: f32 = natural.iter().sum();
        let widths: Vec<f32> = if total_nat <= avail {
            // stretch evenly to the full width
            let extra = (avail - total_nat) / ncols as f32;
            natural.iter().map(|n| n + extra).collect()
        } else {
            let total_min: f32 = minimum.iter().sum();
            let flex: f32 = natural.iter().zip(&minimum).map(|(n, m)| n - m).sum();
            let left = (avail - total_min).max(0.0);
            natural.iter().zip(&minimum).map(|(n, mn)| mn + if flex > 0.0 { (n - mn) / flex * left } else { 0.0 }).map(|w| w * (avail / total_min.max(avail))).collect()
        };
        let cell_lines = |row: &Vec<Vec<Run>>, replaced: &mut usize| -> Vec<Vec<Line>> {
            (0..ncols).map(|c| row.get(c).map(|cell| wrap(cell, widths[c], size, replaced)).unwrap_or_default()).collect()
        };
        let draw_row = |l: &mut Layout, lines: &Vec<Vec<Line>>, is_header: bool, shade: bool| {
            let n = lines.iter().map(|c| c.len()).max().unwrap_or(1).max(1);
            let h = n as f32 * lead + 2.0 * pad;
            let top = l.y;
            let fill = if is_header { Some([0.91, 0.89, 0.97]) } else if shade { Some([0.975, 0.975, 0.985]) } else { None };
            if let Some(fc) = fill {
                l.rect(m, top - h, cw, h, Some(fc), None);
            }
            let mut x = m;
            for (c, cell) in lines.iter().enumerate() {
                let mut yy = top - pad;
                for line in cell {
                    yy -= lead;
                    l.draw_line(line, x + pad, yy + (lead - size) * 0.5 + size * 0.22, size, INK);
                }
                x += widths[c] + 2.0 * pad;
            }
            // borders: bottom line, and column separators
            l.hline(m, m + cw, top - h, [0.80, 0.80, 0.86], 0.5);
            let mut x = m;
            let mut sep = vec![];
            for c in 0..ncols {
                if c > 0 {
                    sep.push(x);
                }
                x += widths[c] + 2.0 * pad;
            }
            for sx in sep {
                l.ops().extend(vec![
                    op("q", vec![]),
                    op("RG", vec![f(0.86), f(0.86), f(0.90)]),
                    op("w", vec![f(0.5)]),
                    op("m", vec![f(sx), f(top)]),
                    op("l", vec![f(sx), f(top - h)]),
                    op("S", vec![]),
                    op("Q", vec![]),
                ]);
            }
            l.y -= h;
        };
        let mut replaced = 0usize;
        let head_lines = header.map(|h| cell_lines(h, &mut replaced));
        let row_h = |lines: &Vec<Vec<Line>>| lines.iter().map(|c| c.len()).max().unwrap_or(1).max(1) as f32 * lead + 2.0 * pad;
        self.gap(3.0);
        let head_h = head_lines.as_ref().map(|h| row_h(h)).unwrap_or(0.0);
        let first_h = rows.first().map(|r| row_h(&cell_lines(r, &mut 0))).unwrap_or(0.0);
        self.ensure(head_h + first_h);
        let table_top = |l: &mut Layout| l.hline(m, m + cw, l.y, [0.70, 0.68, 0.82], 0.8);
        table_top(self);
        if let Some(h) = &head_lines {
            draw_row(self, h, true, false);
        }
        for (i, row) in rows.iter().enumerate() {
            let lines = cell_lines(row, &mut replaced);
            let h = row_h(&lines);
            if self.y - h < self.bottom && !self.at_top() {
                self.new_page();
                table_top(self);
                if let Some(hl) = &head_lines {
                    draw_row(self, hl, true, false); // repeat the header on the new page
                }
            }
            draw_row(self, &lines, false, i % 2 == 1);
        }
        self.replaced += replaced;
        self.y -= base * 0.8;
    }
}

#[derive(Serialize, Debug)]
pub struct CreatePdfResult {
    pub output: String,
    pub pages: usize,
    pub headings: Vec<String>,
    pub tables: usize,
    pub list_items: usize,
    /// Characters the standard PDF fonts can't show (drawn as "?").
    pub replaced_characters: usize,
    pub note: Option<String>,
}

fn plain_text(runs: &[Run]) -> String {
    runs.iter().map(|r| r.text.as_str()).collect::<String>()
}

pub fn create_pdf(
    workspace: &Workspace,
    output_relative_path: &str,
    content: Option<&str>,
    source_relative_path: Option<&str>,
    title: Option<&str>,
    page_size: Option<&str>,
    font_size: Option<f64>,
    page_numbers: bool,
) -> Result<CreatePdfResult, String> {
    let out = prepare_output(workspace, output_relative_path, &[])?;
    let (text, plain) = match (content.filter(|c| !c.trim().is_empty()), source_relative_path.filter(|s| !s.trim().is_empty())) {
        (Some(_), Some(_)) => return Err("Give either 'content' or 'source_relative_path', not both.".into()),
        (None, None) => return Err("Nothing to write: give 'content' (markdown/text) or 'source_relative_path' (.md or .txt file).".into()),
        (Some(c), None) => (c.to_string(), false),
        (None, Some(src)) => {
            let lower = src.to_lowercase();
            let plain = lower.ends_with(".txt") || lower.ends_with(".log");
            if !(plain || lower.ends_with(".md") || lower.ends_with(".markdown")) {
                return Err(format!("'{}' must be a .md or .txt file. For Word files use convert_to_pdf.", src));
            }
            let p = workspace.resolve(src)?;
            let bytes = fs::read(&p).map_err(|_| format!("'{}' does not exist or can't be read.", src))?;
            (String::from_utf8_lossy(&bytes).into_owned(), plain)
        }
    };
    if text.chars().count() > MAX_CONTENT_CHARS {
        return Err(format!("The text is too long (over {} characters).", MAX_CONTENT_CHARS));
    }
    let (w, h) = match page_size.unwrap_or("A4").to_lowercase().as_str() {
        "a4" | "" => (595.0, 842.0),
        "letter" | "us letter" => (612.0, 792.0),
        "a5" => (420.0, 595.0),
        "legal" => (612.0, 1008.0),
        "a4-landscape" | "a4 landscape" | "landscape" => (842.0, 595.0),
        other => return Err(format!("Unknown page_size '{}'. Use A4, Letter, A5, Legal or A4-landscape.", other)),
    };
    let base = font_size.unwrap_or(11.0).clamp(8.0, 16.0) as f32;

    let mut blocks = if plain { parse_plain(&text) } else { parse_markdown(&text) };
    if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
        let already = matches!(blocks.first(), Some(Block::Heading(1, r)) if plain_text(r).trim() == t.trim());
        if !already {
            blocks.insert(0, Block::Heading(1, parse_inline(t.trim(), Style::Bold)));
        }
    }
    if blocks.is_empty() {
        return Err("The text has nothing to put on a page.".into());
    }

    let mut layout = Layout::new(w, h);
    for b in &blocks {
        layout.block(b, base);
        if layout.pages.len() > MAX_CREATED_PAGES {
            return Err(format!("This would be more than {} pages.", MAX_CREATED_PAGES));
        }
    }
    // a trailing empty page (e.g. after a final \newpage) is dropped
    if layout.pages.len() > 1 && layout.pages.last().map_or(false, |p| p.is_empty()) {
        layout.pages.pop();
    }
    let total = layout.pages.len();
    if page_numbers {
        for (i, ops) in layout.pages.iter_mut().enumerate() {
            let label = format!("Page {} of {}", i + 1, total).into_bytes();
            let tw = text_width(Style::Regular, &label, 9.0);
            ops.extend(vec![
                op("BT", vec![]),
                op("rg", vec![f(MUTED[0]), f(MUTED[1]), f(MUTED[2])]),
                op("Tf", vec![Object::Name(b"F1".to_vec()), f(9.0)]),
                op("Td", vec![f((w - tw) / 2.0), f(30.0)]),
                op("Tj", vec![pdf_string(label)]),
                op("ET", vec![]),
            ]);
        }
    }

    // ---- build the document
    let mut doc = Document::with_version("1.5");
    let pages_id = doc.new_object_id();
    let mut fonts = Dictionary::new();
    for st in [Style::Regular, Style::Bold, Style::Italic, Style::BoldItalic, Style::Mono] {
        let id = standard_font(&mut doc, st.base_font());
        fonts.set(st.key(), Object::Reference(id));
    }
    let resources = doc.add_object(dictionary! { "Font" => fonts });
    let mut kids = Vec::with_capacity(total);
    for ops in std::mem::take(&mut layout.pages) {
        let cid = doc.add_object(content_stream(ops)?);
        let pid = doc.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), Object::Real(w), Object::Real(h)],
            "Resources" => resources,
            "Contents" => cid,
        });
        kids.push(Object::Reference(pid));
    }
    doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => kids, "Count" => total as i64 }));
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
    doc.trailer.set("Root", catalog);
    let headings: Vec<String> = blocks.iter().filter_map(|b| if let Block::Heading(_, r) = b { Some(plain_text(r)) } else { None }).collect();
    let doc_title = title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).or_else(|| headings.first().cloned());
    let mut info = dictionary! { "Producer" => Object::string_literal("AI CoWorker") };
    if let Some(t) = &doc_title {
        let mut scratch = 0;
        info.set("Title", pdf_string(to_winansi(t, &mut scratch)));
    }
    let info_id = doc.add_object(info);
    doc.trailer.set("Info", info_id);
    save(&mut doc, &out)?;

    let replaced = layout.replaced;
    Ok(CreatePdfResult {
        output: output_relative_path.to_string(),
        pages: total,
        headings: headings.into_iter().take(40).collect(),
        tables: blocks.iter().filter(|b| matches!(b, Block::Table { .. })).count(),
        list_items: blocks.iter().filter(|b| matches!(b, Block::Item { .. })).count(),
        replaced_characters: replaced,
        note: (replaced > 0).then(|| format!("{} character(s) could not be shown with the standard PDF fonts (only Western European text is supported) and were drawn as '?'. Tell the user.", replaced)),
    })
}

// =====================================================================
// shared page helpers for stamp/rotate
// =====================================================================

fn num(o: &Object) -> Option<f32> {
    match o {
        Object::Integer(i) => Some(*i as f32),
        Object::Real(r) => Some(*r),
        _ => None,
    }
}

fn resolve<'a>(doc: &'a Document, o: &'a Object) -> &'a Object {
    match o {
        Object::Reference(id) => doc.get_object(*id).unwrap_or(o),
        _ => o,
    }
}

/// The visible box (CropBox, else MediaBox) as [x0, y0, x1, y1].
fn visible_box(doc: &Document, page: &Dictionary) -> [f32; 4] {
    for key in [b"CropBox".as_slice(), b"MediaBox".as_slice()] {
        if let Ok(o) = page.get(key) {
            if let Ok(arr) = resolve(doc, o).as_array() {
                let v: Vec<f32> = arr.iter().filter_map(|x| num(resolve(doc, x))).collect();
                if v.len() == 4 {
                    return [v[0].min(v[2]), v[1].min(v[3]), v[0].max(v[2]), v[1].max(v[3])];
                }
            }
        }
    }
    [0.0, 0.0, 612.0, 792.0]
}

fn page_rotation(doc: &Document, page: &Dictionary) -> i64 {
    page.get(b"Rotate").ok().and_then(|o| match resolve(doc, o) {
        Object::Integer(i) => Some(*i),
        Object::Real(r) => Some(*r as i64),
        _ => None,
    }).unwrap_or(0).rem_euclid(360) / 90 * 90
}

fn selected_pages(spec: Option<&str>, total: u32) -> Result<Vec<u32>, String> {
    match spec.map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all")) {
        None => Ok((1..=total).collect()),
        Some(s) => Ok(parse_pages(s, total)?.into_iter().collect()),
    }
}

fn dict_or_ref(doc: &Document, o: Option<&Object>) -> Dictionary {
    match o.map(|o| resolve(doc, o)) {
        Some(Object::Dictionary(d)) => d.clone(),
        _ => Dictionary::new(),
    }
}

fn free_key(d: &Dictionary, prefix: &str) -> String {
    (0..).map(|i| format!("{}{}", prefix, i)).find(|k| !d.has(k.as_bytes())).unwrap()
}

// =====================================================================
// stamp_pdf: page numbers and/or watermark
// =====================================================================

#[derive(Serialize, Debug)]
pub struct StampResult {
    pub output: String,
    pub total_pages: usize,
    pub pages_stamped: usize,
    pub first_number: Option<String>,
    pub last_number: Option<String>,
    pub watermark: Option<String>,
    pub replaced_characters: usize,
}

pub fn stamp_pdf(
    workspace: &Workspace,
    relative_path: &str,
    output_relative_path: &str,
    page_numbers: bool,
    number_format: Option<&str>,
    position: Option<&str>,
    start_at: Option<i64>,
    pages: Option<&str>,
    watermark: Option<&str>,
) -> Result<StampResult, String> {
    let watermark = watermark.map(str::trim).filter(|w| !w.is_empty());
    if !page_numbers && watermark.is_none() {
        return Err("Nothing to add: set page_numbers=true and/or give a watermark text.".into());
    }
    let fmt = number_format.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("Page {n} of {total}");
    if page_numbers && !fmt.contains("{n}") {
        return Err("number_format must contain {n} (and may contain {total}), e.g. \"Page {n} of {total}\" or \"- {n} -\".".into());
    }
    if watermark.map_or(false, |w| w.chars().count() > 60) {
        return Err("Keep the watermark short (60 characters at most).".into());
    }
    let pos = position.unwrap_or("bottom-center").trim().to_lowercase().replace(['_', ' '], "-");
    let (vert, horiz) = match pos.as_str() {
        "bottom-center" | "bottom" | "bottom-centre" => ("bottom", "center"),
        "bottom-right" => ("bottom", "right"),
        "bottom-left" => ("bottom", "left"),
        "top-center" | "top" | "top-centre" => ("top", "center"),
        "top-right" => ("top", "right"),
        "top-left" => ("top", "left"),
        other => return Err(format!("Unknown position '{}'. Use bottom-center, bottom-right, bottom-left, top-center, top-right or top-left.", other)),
    };
    let start = start_at.unwrap_or(1);
    if !(0..=100_000).contains(&start) {
        return Err("start_at must be between 0 and 100000.".into());
    }

    let (mut doc, path) = load_pdf(workspace, relative_path)?;
    let out = prepare_output(workspace, output_relative_path, &[path])?;
    let page_map: BTreeMap<u32, ObjectId> = doc.get_pages();
    let total = page_map.len() as u32;
    let chosen = selected_pages(pages, total)?;
    let count = chosen.len() as i64;

    let num_font = standard_font(&mut doc, "Helvetica");
    let wm_font = standard_font(&mut doc, "Helvetica-Bold");
    let gs = doc.add_object(dictionary! { "Type" => "ExtGState", "ca" => Object::Real(0.16), "CA" => Object::Real(0.16) });
    let q_open = doc.add_object(Stream::new(dictionary! {}, b"q\n".to_vec()));

    let mut replaced = 0usize;
    let wm_bytes = watermark.map(|w| to_winansi(w, &mut replaced));
    let label_for = |i: i64| fmt.replace("{n}", &(start + i).to_string()).replace("{total}", &(start - 1 + count).to_string());
    let mut first = None;
    let mut last = None;

    for (i, pno) in chosen.iter().enumerate() {
        let id = page_map[pno];
        let mut page = page_with_inherited(&doc, id)?;
        let [x0, y0, x1, y1] = visible_box(&doc, &page);
        let rot = page_rotation(&doc, &page);
        let (bw, bh) = (x1 - x0, y1 - y0);
        // matrix from upright "viewer" space (W x H) to the page's own space
        let (vw, vh, m) = match rot {
            90 => (bh, bw, [0.0, 1.0, -1.0, 0.0, x0 + bw, y0]),
            180 => (bw, bh, [-1.0, 0.0, 0.0, -1.0, x0 + bw, y0 + bh]),
            270 => (bh, bw, [0.0, -1.0, 1.0, 0.0, x0, y0 + bh]),
            _ => (bw, bh, [1.0, 0.0, 0.0, 1.0, x0, y0]),
        };

        // resources: copy (never modify a shared dictionary) and add ours
        let mut res = dict_or_ref(&doc, page.get(b"Resources").ok());
        let mut fonts = dict_or_ref(&doc, res.get(b"Font").ok());
        let mut states = dict_or_ref(&doc, res.get(b"ExtGState").ok());
        let fk_num = free_key(&fonts, "AICWn");
        fonts.set(fk_num.clone(), Object::Reference(num_font));
        let fk_wm = free_key(&fonts, "AICWw");
        fonts.set(fk_wm.clone(), Object::Reference(wm_font));
        let gk = free_key(&states, "AICWgs");
        states.set(gk.clone(), Object::Reference(gs));
        res.set("Font", Object::Dictionary(fonts));
        res.set("ExtGState", Object::Dictionary(states));
        page.set("Resources", Object::Dictionary(res));

        let mut ops = vec![op("Q", vec![]), op("q", vec![]), op("cm", m.iter().map(|&v| f(v)).collect())];
        if let Some(wb) = &wm_bytes {
            let diag = (vw * vw + vh * vh).sqrt();
            let unit = text_width(Style::Bold, wb, 1.0).max(0.1);
            let size = (diag * 0.62 / unit).clamp(16.0, 160.0);
            let tw = unit * size;
            let ang = vh.atan2(vw);
            let (s, c) = ang.sin_cos();
            ops.extend(vec![
                op("q", vec![]),
                op("gs", vec![Object::Name(gk.as_bytes().to_vec())]),
                op("cm", vec![f(c), f(s), f(-s), f(c), f(vw / 2.0), f(vh / 2.0)]),
                op("BT", vec![]),
                op("rg", vec![f(0.55), f(0.10), f(0.12)]),
                op("Tf", vec![Object::Name(fk_wm.as_bytes().to_vec()), f(size)]),
                op("Td", vec![f(-tw / 2.0), f(-size * 0.35)]),
                op("Tj", vec![pdf_string(wb.clone())]),
                op("ET", vec![]),
                op("Q", vec![]),
            ]);
        }
        if page_numbers {
            let label = label_for(i as i64);
            let bytes = to_winansi(&label, &mut replaced);
            let size = 10.0;
            let tw = text_width(Style::Regular, &bytes, size);
            let edge = 36.0f32.min(vw * 0.08);
            let x = match horiz { "left" => edge, "right" => vw - edge - tw, _ => (vw - tw) / 2.0 };
            let y = if vert == "top" { vh - 26.0 - size * 0.7 } else { 24.0 };
            ops.extend(vec![
                op("BT", vec![]),
                op("rg", vec![f(0.25), f(0.25), f(0.28)]),
                op("Tf", vec![Object::Name(fk_num.as_bytes().to_vec()), f(size)]),
                op("Td", vec![f(x), f(y)]),
                op("Tj", vec![pdf_string(bytes)]),
                op("ET", vec![]),
            ]);
            if first.is_none() {
                first = Some(label.clone());
            }
            last = Some(label);
        }
        ops.push(op("Q", vec![]));
        let mut ours = Content { operations: ops }.encode().map_err(|e| format!("Could not build stamp: {}", e))?;
        ours.insert(0, b'\n');
        let ours_id = doc.add_object(Stream::new(dictionary! {}, ours));

        // contents = [ "q" , original..., "Q + ours" ]  (original drawing state is isolated)
        let mut arr = vec![Object::Reference(q_open)];
        match page.get(b"Contents").ok() {
            Some(Object::Reference(r)) => match doc.get_object(*r) {
                Ok(Object::Array(a)) => arr.extend(a.iter().cloned()),
                _ => arr.push(Object::Reference(*r)),
            },
            Some(Object::Array(a)) => arr.extend(a.iter().cloned()),
            _ => {}
        }
        arr.push(Object::Reference(ours_id));
        page.set("Contents", Object::Array(arr));
        doc.objects.insert(id, Object::Dictionary(page));
    }
    save(&mut doc, &out)?;
    Ok(StampResult {
        output: output_relative_path.to_string(),
        total_pages: total as usize,
        pages_stamped: chosen.len(),
        first_number: first,
        last_number: last,
        watermark: watermark.map(str::to_string),
        replaced_characters: replaced,
    })
}

// =====================================================================
// rotate_pdf_pages
// =====================================================================

#[derive(Serialize, Debug)]
pub struct RotateResult {
    pub output: String,
    pub total_pages: usize,
    pub pages_rotated: Vec<u32>,
    pub degrees: i64,
}

pub fn rotate_pdf_pages(
    workspace: &Workspace,
    relative_path: &str,
    output_relative_path: &str,
    degrees: i64,
    pages: Option<&str>,
) -> Result<RotateResult, String> {
    let deg = match degrees {
        90 | -270 => 90,
        180 | -180 => 180,
        270 | -90 => 270,
        _ => return Err("degrees must be 90 (clockwise), 180, or 270 / -90 (anticlockwise).".into()),
    };
    let (mut doc, path) = load_pdf(workspace, relative_path)?;
    let out = prepare_output(workspace, output_relative_path, &[path])?;
    let page_map = doc.get_pages();
    let chosen = selected_pages(pages, page_map.len() as u32)?;
    for pno in &chosen {
        let id = page_map[pno];
        let mut page = page_with_inherited(&doc, id)?;
        let now = page_rotation(&doc, &page);
        page.set("Rotate", (now + deg) % 360);
        doc.objects.insert(id, Object::Dictionary(page));
    }
    save(&mut doc, &out)?;
    Ok(RotateResult { output: output_relative_path.to_string(), total_pages: page_map.len(), pages_rotated: chosen, degrees: deg })
}

// =====================================================================
// split_pdf
// =====================================================================

#[derive(Serialize, Debug)]
pub struct SplitPart {
    pub file: String,
    pub pages: String,
    pub page_count: usize,
}

#[derive(Serialize, Debug)]
pub struct SplitResult {
    pub folder: String,
    pub total_pages: usize,
    pub files: Vec<SplitPart>,
}

fn describe_pages(set: &[u32]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < set.len() {
        let a = set[i];
        let mut b = a;
        while i + 1 < set.len() && set[i + 1] == b + 1 {
            i += 1;
            b = set[i];
        }
        parts.push(if a == b { a.to_string() } else { format!("{}-{}", a, b) });
        i += 1;
    }
    parts.join(",")
}

fn join_rel(folder: &str, name: &str) -> String {
    let f = folder.trim().trim_end_matches(['/', '\\']);
    if f.is_empty() || f == "." {
        name.to_string()
    } else {
        format!("{}/{}", f, name)
    }
}

pub fn split_pdf(
    workspace: &Workspace,
    relative_path: &str,
    output_folder: &str,
    every_n_pages: Option<u32>,
    ranges: Option<&[String]>,
) -> Result<SplitResult, String> {
    let (doc, _path) = load_pdf(workspace, relative_path)?;
    let total = doc.get_pages().len() as u32;
    let parts: Vec<Vec<u32>> = match (every_n_pages, ranges.filter(|r| !r.is_empty())) {
        (Some(_), Some(_)) => return Err("Give either every_n_pages or ranges, not both.".into()),
        (_, Some(rs)) => rs.iter().map(|r| parse_pages(r, total).map(|s| s.into_iter().collect())).collect::<Result<_, _>>()?,
        (n, None) => {
            let n = n.unwrap_or(1);
            if n == 0 {
                return Err("every_n_pages must be 1 or more.".into());
            }
            (1..=total).collect::<Vec<_>>().chunks(n as usize).map(|c| c.to_vec()).collect()
        }
    };
    if parts.len() < 2 && ranges.is_none() {
        return Err(format!("This PDF has only {} page(s); splitting every {} page(s) would give one file. Use a smaller number.", total, every_n_pages.unwrap_or(1)));
    }
    if parts.len() > MAX_SPLIT_FILES {
        return Err(format!("That would make {} files; at most {} are allowed. Use a bigger every_n_pages.", parts.len(), MAX_SPLIT_FILES));
    }
    if parts.iter().any(|p| p.len() > MAX_OUTPUT_PAGES) {
        return Err(format!("A part can have at most {} pages.", MAX_OUTPUT_PAGES));
    }
    let stem = Path::new(relative_path).file_stem().and_then(|s| s.to_str()).unwrap_or("part").to_string();
    let width = total.to_string().len().max(2);
    let mut names = Vec::new();
    for (i, p) in parts.iter().enumerate() {
        let contiguous = p.windows(2).all(|w| w[1] == w[0] + 1);
        let name = if !contiguous {
            format!("{}_part{:02}.pdf", stem, i + 1)
        } else if p.len() == 1 {
            format!("{}_p{:0w$}.pdf", stem, p[0], w = width)
        } else {
            format!("{}_p{:0w$}-{:0w$}.pdf", stem, p[0], p[p.len() - 1], w = width)
        };
        if names.contains(&name) {
            return Err(format!("Two parts would both be named '{}' (the same pages twice?).", name));
        }
        names.push(name);
    }
    // check every target first: nothing is written if any name is taken
    let folder_abs = workspace.resolve(if output_folder.trim().is_empty() { "." } else { output_folder })?;
    let made_folder = !folder_abs.exists();
    fs::create_dir_all(&folder_abs).map_err(|e| format!("Could not create '{}': {}", output_folder, e))?;
    let undo_folder = || {
        if made_folder {
            let _ = fs::remove_dir(&folder_abs);
        }
    };
    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    for n in &names {
        let rel = join_rel(output_folder, n);
        let abs = match require_pdf(&rel).and_then(|_| workspace.resolve(&rel)) {
            Ok(a) => a,
            Err(e) => {
                undo_folder();
                return Err(e);
            }
        };
        if abs.exists() {
            undo_folder();
            return Err(format!("'{}' already exists. Choose another output_folder; nothing was written.", rel));
        }
        targets.push((rel, abs));
    }

    let mut written: Vec<PathBuf> = Vec::new();
    let mut files = Vec::new();
    for (part, (rel, abs)) in parts.iter().zip(&targets) {
        let mut d = doc.clone();
        let drop: Vec<u32> = (1..=total).filter(|n| !part.contains(n)).collect();
        d.delete_pages(&drop);
        let r = (|| {
            for id in d.get_pages().into_values().collect::<Vec<_>>() {
                let pd = page_with_inherited(&d, id)?;
                d.objects.insert(id, Object::Dictionary(pd));
            }
            save(&mut d, abs)
        })();
        if let Err(e) = r {
            for w in &written {
                let _ = fs::remove_file(w);
            }
            undo_folder();
            return Err(format!("Splitting stopped at '{}': {}. Files already made were removed.", rel, e));
        }
        written.push(abs.clone());
        files.push(SplitPart { file: rel.clone(), pages: describe_pages(part), page_count: part.len() });
    }
    Ok(SplitResult { folder: if output_folder.trim().is_empty() { ".".into() } else { output_folder.trim().to_string() }, total_pages: total as usize, files })
}

// =====================================================================
// compress_pdf
// =====================================================================

#[derive(Serialize, Debug)]
pub struct CompressResult {
    /// None when no smaller file could be made (nothing is written then).
    pub output: Option<String>,
    pub level: String,
    pub original_size: String,
    pub new_size: String,
    pub saved_percent: f64,
    pub images_recompressed: usize,
    pub images_left_as_is: usize,
    pub note: Option<String>,
}

fn human(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{:.1} MB", b as f64 / 1048576.0)
    } else if b >= 1024 {
        format!("{:.0} KB", b as f64 / 1024.0)
    } else {
        format!("{} B", b)
    }
}

/// Number of colour components if this image is a plain 8-bit gray/RGB JPEG
/// we can safely re-encode; None otherwise (CMYK, masks, decode arrays…).
fn jpeg_components(doc: &Document, d: &Dictionary) -> Option<u8> {
    let is_dct = match d.get(b"Filter").ok().map(|o| resolve(doc, o)) {
        Some(Object::Name(n)) => n == b"DCTDecode",
        Some(Object::Array(a)) => a.len() == 1 && matches!(resolve(doc, &a[0]), Object::Name(n) if n == b"DCTDecode"),
        _ => false,
    };
    if !is_dct || d.has(b"Decode") || d.has(b"Mask") || matches!(d.get(b"ImageMask"), Ok(Object::Boolean(true))) {
        return None;
    }
    if let Ok(bpc) = d.get(b"BitsPerComponent") {
        if num(resolve(doc, bpc)) != Some(8.0) {
            return None;
        }
    }
    match d.get(b"ColorSpace").ok().map(|o| resolve(doc, o)) {
        Some(Object::Name(n)) if n == b"DeviceRGB" => Some(3),
        Some(Object::Name(n)) if n == b"DeviceGray" => Some(1),
        Some(Object::Array(a)) if a.len() == 2 && matches!(resolve(doc, &a[0]), Object::Name(n) if n == b"ICCBased") => {
            match resolve(doc, &a[1]) {
                Object::Stream(s) => match s.dict.get(b"N").ok().and_then(num) {
                    Some(n) if n == 1.0 => Some(1),
                    Some(n) if n == 3.0 => Some(3),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

pub fn compress_pdf(
    workspace: &Workspace,
    relative_path: &str,
    output_relative_path: &str,
    level: Option<&str>,
) -> Result<CompressResult, String> {
    let level = level.unwrap_or("balanced").trim().to_lowercase();
    let images = match level.as_str() {
        "lossless" => None,
        "balanced" | "medium" | "" => Some((1600u32, 72u8)),
        "strong" | "small" | "max" => Some((1100u32, 55u8)),
        other => return Err(format!("Unknown level '{}'. Use lossless, balanced or strong.", other)),
    };
    let level = match level.as_str() { "medium" | "" => "balanced".to_string(), "small" | "max" => "strong".to_string(), l => l.to_string() };
    let (mut doc, path) = load_pdf(workspace, relative_path)?;
    let out = prepare_output(workspace, output_relative_path, &[path.clone()])?;
    let original = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let mut redone = 0usize;
    let mut kept = 0usize;
    let ids: Vec<ObjectId> = doc.objects.iter().filter_map(|(id, o)| match o {
        Object::Stream(s) if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") => Some(*id),
        _ => None,
    }).collect();
    for id in ids {
        let Some((max_dim, quality)) = images else {
            kept += 1;
            continue;
        };
        let comps = match doc.get_object(id) {
            Ok(Object::Stream(s)) => jpeg_components(&doc, &s.dict),
            _ => None,
        };
        let Some(comps) = comps else {
            kept += 1;
            continue;
        };
        let Ok(Object::Stream(s)) = doc.get_object(id) else { continue };
        let old_len = s.content.len();
        let Ok(img) = image::load_from_memory_with_format(&s.content, image::ImageFormat::Jpeg) else {
            kept += 1;
            continue;
        };
        let (w, h) = (img.width(), img.height());
        let img = if w.max(h) > max_dim {
            img.resize(max_dim, max_dim, image::imageops::FilterType::CatmullRom)
        } else {
            img
        };
        let mut buf = Vec::new();
        let enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut buf, quality);
        let ok = if comps == 1 { img.to_luma8().write_with_encoder(enc).is_ok() } else { img.to_rgb8().write_with_encoder(enc).is_ok() };
        if !ok || buf.len() as f64 > old_len as f64 * 0.9 {
            kept += 1;
            continue;
        }
        let (nw, nh) = (img.width(), img.height());
        if let Ok(Object::Stream(s)) = doc.get_object_mut(id) {
            s.dict.set("Width", nw as i64);
            s.dict.set("Height", nh as i64);
            s.dict.set("Filter", "DCTDecode");
            s.dict.remove(b"DecodeParms");
            s.set_content(buf);
            s.allows_compression = false;
            redone += 1;
        }
    }
    // embedded page thumbnails are only for old viewers; drop them
    for pid in doc.get_pages().into_values().collect::<Vec<_>>() {
        if let Ok(Object::Dictionary(d)) = doc.get_object_mut(pid) {
            d.remove(b"Thumb");
        }
    }
    doc.compress();
    doc.prune_objects();
    doc.renumber_objects();
    let mut bytes = Vec::new();
    let opts = lopdf::SaveOptions::builder().use_object_streams(true).use_xref_streams(true).compression_level(9).build();
    doc.save_with_options(&mut bytes, opts).map_err(|e| format!("Failed to build the smaller PDF: {}", e))?;
    let new_len = bytes.len() as u64;
    let saved = if original > 0 { ((original as f64 - new_len as f64) / original as f64 * 1000.0).round() / 10.0 } else { 0.0 };
    if new_len as f64 >= original as f64 * 0.97 {
        let hint = if level == "lossless" { " Try level \"balanced\" to shrink photos." } else { "" };
        return Ok(CompressResult {
            output: None,
            level,
            original_size: human(original),
            new_size: human(new_len),
            saved_percent: saved.max(0.0),
            images_recompressed: redone,
            images_left_as_is: kept,
            note: Some(format!(
                "This PDF is already compact: the best result was {} vs {} now, so no new file was written.{}",
                human(new_len),
                human(original),
                hint
            )),
        });
    }
    fs::write(&out, &bytes).map_err(|e| {
        let _ = fs::remove_file(&out);
        format!("Failed to write PDF: {}", e)
    })?;
    Ok(CompressResult {
        output: Some(output_relative_path.to_string()),
        level,
        original_size: human(original),
        new_size: human(new_len),
        saved_percent: saved,
        images_recompressed: redone,
        images_left_as_is: kept,
        note: (redone > 0).then(|| "Photos were re-saved at a lower resolution/quality; text and vector drawings are unchanged.".to_string()),
    })
}

// =====================================================================
// JSON entry point (used by the Tauri commands / agent dispatch)
// =====================================================================

/// Runs one of the five tools from its JSON arguments.
pub fn run_json(workspace: &Workspace, tool: &str, a: &serde_json::Value) -> Result<serde_json::Value, String> {
    let s = |k: &str| a.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let req = |k: &str| s(k).filter(|v| !v.trim().is_empty()).ok_or_else(|| format!("Missing required argument '{}'", k));
    let b = |k: &str, d: bool| a.get(k).and_then(|v| v.as_bool()).unwrap_or(d);
    let n = |k: &str| a.get(k).and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)).or_else(|| v.as_str().and_then(|t| t.trim().parse().ok())));
    fn to<T: Serialize>(r: Result<T, String>) -> Result<serde_json::Value, String> {
        r.and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string()))
    }
    match tool {
        "create_pdf" => to(create_pdf(
            workspace,
            &req("output_relative_path")?,
            s("content").as_deref(),
            s("source_relative_path").as_deref(),
            s("title").as_deref(),
            s("page_size").as_deref(),
            a.get("font_size").and_then(|v| v.as_f64()),
            b("page_numbers", true),
        )),
        "stamp_pdf" => to(stamp_pdf(
            workspace,
            &req("relative_path")?,
            &req("output_relative_path")?,
            b("page_numbers", false),
            s("number_format").as_deref(),
            s("position").as_deref(),
            n("start_at"),
            s("pages").as_deref(),
            s("watermark").as_deref(),
        )),
        "rotate_pdf_pages" => to(rotate_pdf_pages(
            workspace,
            &req("relative_path")?,
            &req("output_relative_path")?,
            n("degrees").ok_or("Missing required argument 'degrees' (90, 180 or 270)")?,
            s("pages").as_deref(),
        )),
        "split_pdf" => {
            let ranges: Option<Vec<String>> = a.get("ranges").and_then(|v| v.as_array()).map(|arr| arr.iter().filter_map(|x| x.as_str().map(str::to_string)).collect());
            let every = n("every_n_pages").map(|v| v.clamp(0, u32::MAX as i64) as u32);
            to(split_pdf(workspace, &req("relative_path")?, &s("output_folder").unwrap_or_default(), every, ranges.as_deref()))
        }
        "compress_pdf" => to(compress_pdf(workspace, &req("relative_path")?, &req("output_relative_path")?, s("level").as_deref())),
        other => Err(format!("Unknown PDF tool '{}'", other)),
    }
}

// ---------------------------------------------------------------
// Tests: `cargo test pdf_tools`
// ---------------------------------------------------------------
#[cfg(test)]
mod tests {
    use super::*;

    fn ws(tag: &str) -> (PathBuf, Workspace) {
        let base = std::env::temp_dir().join(format!("aicw_pdft_{}_{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let dir = base.join("ws");
        fs::create_dir_all(&dir).unwrap();
        let w = Workspace::new(dir.to_str().unwrap()).unwrap();
        (dir, w)
    }

    fn text_of(path: &Path) -> String {
        pdf_extract::extract_text(path).unwrap_or_default()
    }

    fn pages_text(path: &Path) -> Vec<String> {
        let doc = Document::load(path).unwrap();
        let pages: Vec<u32> = doc.get_pages().keys().copied().collect();
        pages.iter().map(|p| doc.extract_text(&[*p]).unwrap_or_default()).collect()
    }

    const NOTES: &str = "# Quarterly Report\n\nIntro with **bold**, *italic* and `code`, see [docs](https://example.com).\n\n## Numbers\n\n| Region | Sales | Note |\n|---|---:|---|\n| East | 9,700 | best quarter |\n| West | 4,100 | – |\n\n- first point\n- second point\n  continues here\n  - nested\n1. one\n2. two\n\n> a quote\n\n```\nfn main() {}\n```\n\n---\n\nCafé ✓ → done. اردو";

    #[test]
    fn pdf_tools_create_from_markdown() {
        let (dir, w) = ws("create");
        let r = create_pdf(&w, "notes.pdf", Some(NOTES), None, None, None, None, true).unwrap();
        assert_eq!(r.pages, 1);
        assert_eq!(r.headings, vec!["Quarterly Report", "Numbers"]);
        assert_eq!(r.tables, 1);
        assert_eq!(r.list_items, 5);
        assert_eq!(r.replaced_characters, 4, "4 Urdu letters can't be drawn");
        assert!(r.note.is_some());
        let t = text_of(&dir.join("notes.pdf"));
        for want in ["Quarterly Report", "East", "9,700", "best quarter", "second point", "continues here", "fn main()", "Page 1 of 1", "Café", "-> done", "(https://example.com)"] {
            assert!(t.contains(want), "missing {:?} in {}", want, t);
        }
        // never overwrites
        assert!(create_pdf(&w, "notes.pdf", Some("x"), None, None, None, None, true).unwrap_err().contains("already exists"));
        // plain text keeps its lines; .docx sources are pointed at convert_to_pdf
        fs::write(dir.join("addr.txt"), "Line one\nLine two *not italic*\n\nNext para").unwrap();
        let r = create_pdf(&w, "addr.pdf", None, Some("addr.txt"), Some("Address"), Some("Letter"), None, false).unwrap();
        assert_eq!(r.headings, vec!["Address"]);
        let t = text_of(&dir.join("addr.pdf"));
        assert!(t.contains("*not italic*") && !t.contains("Page 1"), "{}", t);
        assert!(create_pdf(&w, "x.pdf", None, Some("a.docx"), None, None, None, true).unwrap_err().contains("convert_to_pdf"));
        assert!(create_pdf(&w, "../x.pdf", Some("x"), None, None, None, None, true).is_err());
    }

    #[test]
    fn pdf_tools_long_text_flows_onto_numbered_pages() {
        let (dir, w) = ws("long");
        let mut md = String::from("# Long\n\n| # | Item |\n|---|---|\n");
        for i in 1..=90 {
            md.push_str(&format!("| {} | row {} |\n", i, i));
        }
        for i in 1..=60 {
            md.push_str(&format!("\nParagraph {} with some words to wrap across the line and fill the page nicely for testing.\n", i));
        }
        md.push_str("\n\\newpage\n\nLast page.\n");
        let r = create_pdf(&w, "long.pdf", Some(&md), None, None, None, None, true).unwrap();
        assert!(r.pages >= 4, "{}", r.pages);
        let pages = pages_text(&dir.join("long.pdf"));
        assert_eq!(pages.len(), r.pages);
        for (i, p) in pages.iter().enumerate() {
            assert!(p.contains(&format!("Page {} of {}", i + 1, r.pages)), "page {}: {}", i + 1, p);
        }
        // the header row is repeated on the page where the table continues
        let cont = pages.iter().position(|p| p.contains("row 90")).unwrap();
        assert!(cont > 0 && pages[cont].contains("Item"), "{}", pages[cont]);
        assert!(pages.last().unwrap().contains("Last page."));
        assert!(!pages.last().unwrap().contains("Paragraph"), "\\newpage starts a fresh page");
    }

    fn sample(w: &Workspace, name: &str, n: usize) {
        let md: String = (1..=n).map(|i| format!("Body of page {}\n\n\\newpage\n\n", i)).collect();
        create_pdf(w, name, Some(&md), None, None, None, None, false).unwrap();
    }

    #[test]
    fn pdf_tools_stamp_numbers_and_watermark() {
        let (dir, w) = ws("stamp");
        sample(&w, "r.pdf", 4);
        let before = fs::read(dir.join("r.pdf")).unwrap();
        // rotate one page first: the stamp must still sit upright for the reader
        rotate_pdf_pages(&w, "r.pdf", "rot.pdf", 90, Some("2")).unwrap();
        let s = stamp_pdf(&w, "rot.pdf", "final.pdf", true, None, None, None, None, Some("CONFIDENTIAL")).unwrap();
        assert_eq!((s.total_pages, s.pages_stamped), (4, 4));
        assert_eq!(s.first_number.as_deref(), Some("Page 1 of 4"));
        assert_eq!(s.last_number.as_deref(), Some("Page 4 of 4"));
        let pages = pages_text(&dir.join("final.pdf"));
        for (i, p) in pages.iter().enumerate() {
            assert!(p.contains(&format!("Body of page {}", i + 1)) && p.contains(&format!("Page {} of 4", i + 1)) && p.contains("CONFIDENTIAL"), "{}", p);
        }
        assert_eq!(fs::read(dir.join("r.pdf")).unwrap(), before, "original untouched");
        // skip a cover page: numbering starts at 1 on page 2
        let s = stamp_pdf(&w, "r.pdf", "nocover.pdf", true, Some("- {n} -"), Some("bottom-right"), Some(1), Some("2-"), None).unwrap();
        assert_eq!((s.pages_stamped, s.first_number.as_deref(), s.last_number.as_deref()), (3, Some("- 1 -"), Some("- 3 -")));
        let pages = pages_text(&dir.join("nocover.pdf"));
        assert!(!pages[0].contains("- 1 -") && pages[1].contains("- 1 -"));
        // errors
        assert!(stamp_pdf(&w, "r.pdf", "e.pdf", false, None, None, None, None, None).is_err());
        assert!(stamp_pdf(&w, "r.pdf", "e.pdf", true, Some("Page"), None, None, None, None).unwrap_err().contains("{n}"));
        assert!(stamp_pdf(&w, "r.pdf", "r.pdf", true, None, None, None, None, None).unwrap_err().contains("already exists"));
        assert!(!dir.join("e.pdf").exists());
    }

    #[test]
    fn pdf_tools_rotate_and_split() {
        let (dir, w) = ws("split");
        sample(&w, "doc.pdf", 5);
        let r = rotate_pdf_pages(&w, "doc.pdf", "turned.pdf", -90, Some("1,3")).unwrap();
        assert_eq!((r.pages_rotated.clone(), r.degrees), (vec![1, 3], 270));
        let d = Document::load(dir.join("turned.pdf")).unwrap();
        let rots: Vec<i64> = d.get_pages().values().map(|id| page_rotation(&d, d.get_dictionary(*id).unwrap())).collect();
        assert_eq!(rots, vec![270, 0, 270, 0, 0]);
        assert!(rotate_pdf_pages(&w, "doc.pdf", "bad.pdf", 45, None).is_err());

        let s = split_pdf(&w, "doc.pdf", "parts", Some(2), None).unwrap();
        let got: Vec<(String, String, usize)> = s.files.iter().map(|p| (p.file.clone(), p.pages.clone(), p.page_count)).collect();
        assert_eq!(got, vec![
            ("parts/doc_p01-02.pdf".into(), "1-2".into(), 2),
            ("parts/doc_p03-04.pdf".into(), "3-4".into(), 2),
            ("parts/doc_p05.pdf".into(), "5".into(), 1),
        ]);
        let t = pages_text(&dir.join("parts/doc_p03-04.pdf"));
        assert!(t[0].contains("Body of page 3") && t[1].contains("Body of page 4"));
        // all-or-nothing: one name taken -> nothing written
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("out/doc_p05.pdf"), b"keep").unwrap();
        assert!(split_pdf(&w, "doc.pdf", "out", Some(1), None).unwrap_err().contains("already exists"));
        assert_eq!(fs::read_dir(dir.join("out")).unwrap().count(), 1);
        // ranges
        let s = split_pdf(&w, "doc.pdf", "", None, Some(&["1".into(), "2-5".into(), "1,5".into()])).unwrap();
        assert_eq!(s.files.iter().map(|p| p.file.as_str()).collect::<Vec<_>>(), vec!["doc_p01.pdf", "doc_p02-05.pdf", "doc_part03.pdf"]);
        assert!(split_pdf(&w, "doc.pdf", "x", None, Some(&["9".into()])).is_err());
    }

    #[test]
    fn pdf_tools_compress_shrinks_photos_only_when_it_helps() {
        let (dir, w) = ws("compress");
        // a big, noisy photo stored at high quality
        let mut img = image::RgbImage::new(2400, 1800);
        let mut seed: u32 = 7;
        for (x, y, p) in img.enumerate_pixels_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let n = (seed >> 24) as u8 / 4;
            *p = image::Rgb([((x / 9) as u8).wrapping_add(n), ((y / 7) as u8).wrapping_add(n), 120u8.wrapping_add(n)]);
        }
        let mut jpg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpg, 95).encode_image(&img).unwrap();
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let im = doc.add_object(Stream::new(dictionary! { "Type" => "XObject", "Subtype" => "Image", "Width" => 2400, "Height" => 1800, "ColorSpace" => "DeviceRGB", "BitsPerComponent" => 8, "Filter" => "DCTDecode" }, jpg));
        let c = doc.add_object(Stream::new(dictionary! {}, b"q 500 0 0 375 50 400 cm /Im0 Do Q".to_vec()));
        let page = doc.add_object(dictionary! { "Type" => "Page", "Parent" => pages_id, "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()], "Contents" => c, "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => im } } });
        doc.objects.insert(pages_id, Object::Dictionary(dictionary! { "Type" => "Pages", "Kids" => vec![page.into()], "Count" => 1 }));
        let cat = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", cat);
        doc.save(dir.join("photo.pdf")).unwrap();

        let r = compress_pdf(&w, "photo.pdf", "small.pdf", None).unwrap();
        assert_eq!(r.output.as_deref(), Some("small.pdf"));
        assert_eq!(r.images_recompressed, 1);
        assert!(r.saved_percent > 30.0, "{:?}", r);
        let d = Document::load(dir.join("small.pdf")).unwrap();
        let widths: Vec<i64> = d.objects.values().filter_map(|o| match o {
            Object::Stream(s) if matches!(s.dict.get(b"Subtype"), Ok(Object::Name(n)) if n == b"Image") => s.dict.get(b"Width").ok().and_then(|v| v.as_i64().ok()),
            _ => None,
        }).collect();
        assert_eq!(widths, vec![1600]);
        // lossless on an already-compact file: honest "no smaller file", nothing written
        let r = compress_pdf(&w, "small.pdf", "smaller.pdf", Some("lossless")).unwrap();
        assert!(r.output.is_none() && r.note.is_some(), "{:?}", r);
        assert!(!dir.join("smaller.pdf").exists());
        assert!(compress_pdf(&w, "photo.pdf", "z.pdf", Some("ultra")).is_err());
    }

    /// Writes sample PDFs to target/pdf-samples for a visual check:
    /// `cargo test pdf_tools_samples -- --ignored`
    #[test]
    #[ignore]
    fn pdf_tools_samples() {
        let out = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/pdf-samples");
        let _ = fs::remove_dir_all(&out);
        fs::create_dir_all(&out).unwrap();
        let w = Workspace::new(out.to_str().unwrap()).unwrap();
        let mut md = String::from(NOTES);
        md.push_str("\n\n## Long table\n\n| Name | Description | Amount |\n|---|---|---|\n");
        for i in 1..=40 {
            md.push_str(&format!("| Item {} | A longer description that has to wrap inside its cell to test row heights {} | {},000 |\n", i, i, i));
        }
        create_pdf(&w, "notes.pdf", Some(&md), None, None, None, None, true).unwrap();
        rotate_pdf_pages(&w, "notes.pdf", "rot.pdf", 90, Some("2")).unwrap();
        stamp_pdf(&w, "rot.pdf", "stamped.pdf", true, None, Some("bottom-right"), None, None, Some("DRAFT")).unwrap();
    }
}

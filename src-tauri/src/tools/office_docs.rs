//! create_docx / create_xlsx — structured Office document writers (Word: see docx_engine.rs,
//! editing Excel: see xlsx_engine.rs).
//!
//! Safety properties (enforced here):
//!  - every path goes through Workspace::resolve (boundary check) and must have the right extension
//!  - hard caps on sheets / rows / columns / cell length / charts
//!  - XLSX: text is ALWAYS written as plain text, even "=SUM(..)" (blocks formula injection, A8);
//!    a formula is only written from an explicit {"formula": "..."} and must pass
//!    xlsx_engine::check_formula (no web addresses, other workbooks, DDE, WEBSERVICE, ...)

use crate::tools::xlsx_engine::{check_formula, col_to_num, date_serial, number_format_code, parse_cell, parse_range};
use crate::workspace::Workspace;
use rust_xlsxwriter::{Chart, ChartType, Format, Formula, Workbook, Worksheet, XlsxError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

const MAX_ROWS: usize = 5000;
const MAX_COLS: usize = 50;
const MAX_SHEETS: usize = 20;
const MAX_CHARTS: usize = 10;
const MAX_CELL_CHARS: usize = 5000;

fn clip(s: &str) -> String {
    s.chars().take(MAX_CELL_CHARS).collect()
}

fn val_to_text(v: &Value) -> String {
    match v {
        Value::String(s) => clip(s),
        Value::Null => String::new(),
        other => clip(&other.to_string()),
    }
}

fn require_ext(path: &Path, want: &str) -> Result<(), String> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    if ext == want {
        Ok(())
    } else {
        Err(format!("relative_path must end with .{}", want))
    }
}

fn xe(e: XlsxError) -> String {
    format!("XLSX error: {}", e)
}

// ---------------------------------------------------------------- DOCX

/// create_docx lives in docx_engine.rs (same block types as edit_docx's insert).
/// `opts` may hold header, footer and page_numbers.
pub fn create_docx(workspace: &Workspace, relative_path: &str, blocks: &Value, opts: &Value) -> Result<Value, String> {
    crate::tools::docx_engine::create_docx(workspace, relative_path, blocks, opts)
}

// ---------------------------------------------------------------- XLSX

fn chart_type(t: &str) -> Result<ChartType, String> {
    Ok(match t.trim().to_lowercase().as_str() {
        "column" | "bar_vertical" => ChartType::Column,
        "bar" => ChartType::Bar,
        "line" => ChartType::Line,
        "pie" => ChartType::Pie,
        "doughnut" | "donut" => ChartType::Doughnut,
        "area" => ChartType::Area,
        "scatter" => ChartType::Scatter,
        other => return Err(format!("chart type '{}' not supported (use column, bar, line, pie, doughnut, area, scatter)", other)),
    })
}

/// "B2:B5" on this sheet -> "='Sheet name'!$B$2:$B$5"
fn chart_range(sheet: &str, r: &str) -> Result<String, String> {
    let (c1, r1, c2, r2) = parse_range(r).ok_or_else(|| format!("chart range '{}' must look like B2:B5", r))?;
    let col = crate::tools::xlsx_engine::num_to_col;
    Ok(format!("='{}'!${}${}:${}${}", sheet.replace('\'', "''"), col(c1), r1, col(c2), r2))
}

/// Writes one sheet's rows. Returns how many formulas were written.
fn write_rows(
    ws: &mut Worksheet,
    start_row: u32,
    rows: &[Value],
    col_formats: &HashMap<u16, Format>,
    date_fmt: &Format,
) -> Result<usize, String> {
    let mut formulas = 0;
    for (r, row) in rows.iter().enumerate() {
        let cells = row.as_array().ok_or_else(|| format!("Row {} must be an array", r + 1))?;
        if cells.len() > MAX_COLS {
            return Err(format!("Row {} has too many columns (max {})", r + 1, MAX_COLS));
        }
        let row_idx = start_row + r as u32;
        for (c, cell) in cells.iter().enumerate() {
            let col = c as u16;
            let fmt = col_formats.get(&col);
            match cell {
                Value::Number(n) => {
                    let v = n.as_f64().unwrap_or(0.0);
                    match fmt {
                        Some(f) => ws.write_number_with_format(row_idx, col, v, f),
                        None => ws.write_number(row_idx, col, v),
                    }
                    .map_err(xe)?;
                }
                Value::Bool(b) => {
                    ws.write_boolean(row_idx, col, *b).map_err(xe)?;
                }
                Value::Null => {}
                Value::Object(o) if o.contains_key("formula") => {
                    let f = check_formula(o["formula"].as_str().unwrap_or(""))
                        .map_err(|e| format!("Row {}, column {}: {}", r + 1, c + 1, e))?;
                    let formula = Formula::new(format!("={}", f));
                    match fmt {
                        Some(fm) => ws.write_formula_with_format(row_idx, col, formula, fm),
                        None => ws.write_formula(row_idx, col, formula),
                    }
                    .map_err(xe)?;
                    formulas += 1;
                }
                Value::Object(o) if o.contains_key("date") => {
                    let d = o["date"].as_str().unwrap_or("");
                    let serial = date_serial(d).ok_or_else(|| format!("Row {}: date '{}' must look like 2026-11-27", r + 1, d))?;
                    // a date always looks like a date, even in a column with a money format
                    ws.write_number_with_format(row_idx, col, serial, date_fmt).map_err(xe)?;
                }
                // Strings (and anything else) are ALWAYS stored as text, never as a formula.
                other => {
                    let text = match other {
                        Value::Object(o) if o.contains_key("text") => val_to_text(&o["text"]),
                        o => val_to_text(o),
                    };
                    ws.write_string(row_idx, col, text).map_err(xe)?;
                }
            }
        }
    }
    Ok(formulas)
}

fn build_sheet(wb: &mut Workbook, spec: &Value, index: usize) -> Result<(String, usize, usize, usize), String> {
    let headers = spec.get("headers").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let rows = spec.get("rows").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if rows.len() > MAX_ROWS {
        return Err(format!("Too many rows (max {})", MAX_ROWS));
    }
    if headers.len() > MAX_COLS {
        return Err(format!("Too many columns (max {})", MAX_COLS));
    }
    let ws = wb.add_worksheet();
    // no fake "0" result for formulas: Excel/LibreOffice calculate them when the file opens,
    // and read_spreadsheet shows "no value yet" + the formula text instead of a wrong 0
    ws.set_formula_result_default("");
    let name = match spec.get("name").or_else(|| spec.get("sheet_name")).and_then(|v| v.as_str()).map(|s| s.trim()).filter(|s| !s.is_empty()) {
        Some(n) => {
            ws.set_name(n).map_err(|e| format!("Invalid sheet name '{}': {}", n, e))?;
            n.to_string()
        }
        None => format!("Sheet{}", index + 1),
    };

    // number formats per column: {"B": "currency_pkr", "C": "percent"}
    let mut col_formats: HashMap<u16, Format> = HashMap::new();
    if let Some(m) = spec.get("number_formats").and_then(|v| v.as_object()) {
        for (col, f) in m {
            let c = col_to_num(col.trim()).ok_or_else(|| format!("number_formats: '{}' is not a column letter", col))?;
            let code = number_format_code(f.as_str().unwrap_or(""));
            col_formats.insert((c - 1) as u16, Format::new().set_num_format(code));
        }
    }
    let date_fmt = Format::new().set_num_format("yyyy-mm-dd");
    let header_fmt = Format::new().set_bold().set_background_color(0xD9E2F3).set_border_bottom(rust_xlsxwriter::FormatBorder::Thin);

    let mut next_row: u32 = 0;
    if !headers.is_empty() {
        for (c, cell) in headers.iter().enumerate() {
            ws.write_string_with_format(0, c as u16, val_to_text(cell), &header_fmt).map_err(xe)?;
        }
        next_row = 1;
        if spec.get("freeze_header").and_then(|v| v.as_bool()).unwrap_or(true) {
            ws.set_freeze_panes(1, 0).map_err(xe)?;
        }
    }
    let formulas = write_rows(ws, next_row, &rows, &col_formats, &date_fmt)?;

    ws.autofit();
    // autofit ignores number formats ("Rs 34,500" is wider than 34500), so size those columns here
    for (&col, _) in col_formats.iter() {
        let mut chars = headers.get(col as usize).map(|h| val_to_text(h).chars().count()).unwrap_or(0);
        for row in &rows {
            if let Some(v) = row.as_array().and_then(|r| r.get(col as usize)) {
                let n = match v {
                    Value::Number(n) => {
                        let digits = format!("{}", n.as_f64().unwrap_or(0.0).abs().trunc() as i64).len();
                        digits + digits / 3 + 6 // separators + "Rs " / decimals / sign
                    }
                    Value::Object(_) => 14, // a formula or date: room for a typical total
                    other => val_to_text(other).chars().count(),
                };
                chars = chars.max(n);
            }
        }
        ws.set_column_width(col, (chars as f64 + 2.0).clamp(10.0, 40.0)).map_err(xe)?;
    }
    if let Some(m) = spec.get("column_widths").and_then(|v| v.as_object()) {
        for (col, w) in m {
            let c = col_to_num(col.trim()).ok_or_else(|| format!("column_widths: '{}' is not a column letter", col))?;
            let w = w.as_f64().filter(|w| (0.5..=255.0).contains(w)).ok_or("column widths must be numbers (characters), 0.5-255")?;
            ws.set_column_width((c - 1) as u16, w).map_err(xe)?;
        }
    }

    // charts: [{type, title, categories: "A2:A5", values: "B2:B5" or series: [{name, values}], cell: "E2"}]
    let charts = spec.get("charts").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    if charts.len() > MAX_CHARTS {
        return Err(format!("Too many charts on one sheet (max {})", MAX_CHARTS));
    }
    let ncols = headers.len().max(rows.iter().filter_map(|r| r.as_array().map(|a| a.len())).max().unwrap_or(0)) as u32;
    for (k, ch) in charts.iter().enumerate() {
        let mut chart = Chart::new(chart_type(ch.get("type").and_then(|v| v.as_str()).unwrap_or("column"))?);
        if let Some(t) = ch.get("title").and_then(|v| v.as_str()) {
            chart.title().set_name(t);
        }
        let cats = ch.get("categories").and_then(|v| v.as_str()).map(|c| chart_range(&name, c)).transpose()?;
        let mut series: Vec<(Option<String>, String)> = Vec::new();
        if let Some(v) = ch.get("values").and_then(|v| v.as_str()) {
            series.push((None, v.to_string()));
        }
        for s in ch.get("series").and_then(|v| v.as_array()).cloned().unwrap_or_default() {
            let v = s.get("values").and_then(|x| x.as_str()).ok_or("each chart series needs 'values' like \"B2:B5\"")?;
            series.push((s.get("name").and_then(|x| x.as_str()).map(|x| x.to_string()), v.to_string()));
        }
        if series.is_empty() || series.len() > 10 {
            return Err(format!("chart {} needs 'values' (or 1-10 'series')", k + 1));
        }
        for (sname, vals) in &series {
            let vr = chart_range(&name, vals)?;
            let s = chart.add_series();
            s.set_values(vr.as_str());
            if let Some(c) = &cats {
                s.set_categories(c.as_str());
            }
            if let Some(n) = sname {
                s.set_name(n.as_str());
            }
        }
        // where: given cell, else to the right of the data, stacked
        let (col, row) = match ch.get("cell").and_then(|v| v.as_str()) {
            Some(c) => parse_cell(c).ok_or_else(|| format!("chart cell '{}' must look like E2", c))?,
            None => (ncols + 2, 2 + k as u32 * 16),
        };
        ws.insert_chart(row - 1, (col - 1) as u16, &chart).map_err(xe)?;
    }
    Ok((name, rows.len(), formulas, charts.len()))
}

/// create_xlsx: one sheet (sheet_name/headers/rows, like before) or several ("sheets": [...]).
pub fn create_xlsx(workspace: &Workspace, relative_path: &str, args: &Value) -> Result<Value, String> {
    let path = workspace.resolve(relative_path)?; // boundary check first, always
    require_ext(&path, "xlsx")?;

    let specs: Vec<Value> = match args.get("sheets").and_then(|v| v.as_array()) {
        Some(s) if !s.is_empty() => s.clone(),
        _ => {
            if args.get("rows").map(|r| !r.is_array()).unwrap_or(false) {
                return Err("'rows' must be an array of arrays".into());
            }
            vec![args.clone()]
        }
    };
    if specs.len() > MAX_SHEETS {
        return Err(format!("Too many sheets (max {})", MAX_SHEETS));
    }
    let mut wb = Workbook::new();
    let mut made = Vec::new();
    for (i, spec) in specs.iter().enumerate() {
        let (name, rows, formulas, charts) = build_sheet(&mut wb, spec, i).map_err(|e| if specs.len() > 1 { format!("Sheet {}: {}", i + 1, e) } else { e })?;
        made.push(json!({ "sheet": name, "rows": rows, "formulas": formulas, "charts": charts }));
    }
    wb.save(&path).map_err(xe)?;
    let fp = crate::tools::xlsx_engine::fingerprint_of(&std::fs::read(&path).map_err(|e| e.to_string())?);
    Ok(json!({ "ok": true, "path": relative_path, "sheets": made, "fingerprint": fp }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xlsx_create_sheets_formulas_charts_and_injection_rule() {
        let dir = std::env::temp_dir().join(format!("aicw_cx_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::new(dir.to_str().unwrap()).unwrap();
        let args = json!({ "sheets": [
            { "name": "Sales", "headers": ["Month", "Sales", "Date"],
              "rows": [["Jan", 100, {"date": "2026-01-31"}], ["Feb", 150, null], ["=HYPERLINK(\"http://x\")", 1, null], ["Total", {"formula": "SUM(B2:B4)"}, null]],
              "number_formats": {"B": "currency_pkr"}, "column_widths": {"A": 20},
              "charts": [{"type": "column", "title": "Sales", "categories": "A2:A3", "values": "B2:B3"}] },
            { "name": "Notes", "rows": [["hello"]] }
        ]});
        let r = create_xlsx(&ws, "out.xlsx", &args).unwrap();
        assert_eq!(r["sheets"][0]["formulas"], 1);
        assert_eq!(r["sheets"][0]["charts"], 1);
        use calamine::{open_workbook, Data, Reader, Xlsx};
        let mut wb: Xlsx<_> = open_workbook(dir.join("out.xlsx")).unwrap();
        assert_eq!(wb.sheet_names(), vec!["Sales", "Notes"]);
        let rg = wb.worksheet_range("Sales").unwrap();
        // text that looks like a formula stays text (A8)
        assert_eq!(rg.get_value((3, 0)), Some(&Data::String("=HYPERLINK(\"http://x\")".into())));
        assert!(matches!(rg.get_value((1, 2)), Some(Data::DateTime(_))));
               // a date in a money-formatted column is still a date (bug seen in a render, 29 Nov)
        let r2 = create_xlsx(&ws, "d.xlsx", &json!({"rows": [[{"date": "2026-11-29"}]], "number_formats": {"A": "currency_pkr"}})).unwrap();
        assert_eq!(r2["ok"], true);
        let mut wd: Xlsx<_> = open_workbook(dir.join("d.xlsx")).unwrap();
        assert!(matches!(wd.worksheet_range("Sheet1").unwrap().get_value((0, 0)), Some(Data::DateTime(_))));
        assert!(wb.worksheet_formula("Sales").unwrap().used_cells().any(|(_, _, f)| f == "SUM(B2:B4)"));
        let names: Vec<String> = zip::ZipArchive::new(std::fs::File::open(dir.join("out.xlsx")).unwrap()).unwrap().file_names().map(|s| s.to_string()).collect();
        assert!(names.iter().any(|n| n.contains("charts/chart1.xml")));
        // old one-sheet form still works; a dangerous formula is refused
        assert!(create_xlsx(&ws, "old.xlsx", &json!({"sheet_name": "S", "headers": ["a"], "rows": [[1]]})).is_ok());
        let e = create_xlsx(&ws, "bad.xlsx", &json!({"rows": [[{"formula": "WEBSERVICE(\"http://evil\")"}]]})).unwrap_err();
        assert!(e.contains("web address") || e.contains("WEBSERVICE"), "{}", e);
        assert!(create_xlsx(&ws, "../x.xlsx", &args).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
    
/// Writes sample files to src-tauri/target/office-samples so they can be opened in real
/// Word / Excel (the "no repair popup" check). Run: cargo test --lib office_samples -- --ignored
#[cfg(test)]
mod samples {
    use super::*;

    #[test]
    #[ignore]
    fn office_samples() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join("office-samples");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ws = Workspace::new(dir.to_str().unwrap()).unwrap();
        let img = image::RgbImage::from_fn(400, 200, |x, y| image::Rgb([(x / 2) as u8, 90, (y + 50) as u8]));
        img.save(dir.join("picture.png")).unwrap();

        // 1. Word: created with every block type
        create_docx(&ws, "1_word_created.docx", &json!([
            {"type": "title", "text": "AI CoWorker Test Report"},
            {"type": "paragraph", "text": "Made by **create_docx** with *italic*, ~~strike~~ and a coloured run.", "align": "justify"},
            {"type": "paragraph", "runs": [{"text": "Red bold ", "bold": true, "color": "red"}, {"text": "big text", "size": 16}]},
            {"type": "heading", "level": 1, "text": "Lists"},
            {"type": "bullet_list", "items": ["one", {"text": "nested", "level": 1}, "two"]},
            {"type": "numbered_list", "items": ["first", "second"]},
            {"type": "heading", "level": 2, "text": "Table and picture"},
            {"type": "table", "headers": ["Task", "Result"], "rows": [["S1", "pass"], ["A4", "pass"]]},
            {"type": "image", "path": "picture.png", "width_cm": 8, "caption": "Figure 1: a test picture"},
            {"type": "page_break"},
            {"type": "heading", "level": 3, "text": "Page two"}
        ]), &json!({"header": "PIEAS FYP", "page_numbers": true})).unwrap();

        // 2. Word: the same file, then edited with every operation
        std::fs::copy(dir.join("1_word_created.docx"), dir.join("2_word_edited.docx")).unwrap();
        crate::tools::docx_engine::edit_docx(&ws, "2_word_edited.docx", &json!([
            {"op": "replace_text", "find": "AI CoWorker Test Report", "replace": "AI CoWorker Edited Report"},
            {"op": "set_text", "block": 3, "text": "This paragraph was rewritten."},
            {"op": "insert", "after": 2, "blocks": [{"type": "paragraph", "text": "An inserted paragraph."}, {"type": "bullet_list", "items": ["inserted bullet"]}]},
            {"op": "format", "text": "coloured run", "bold": true, "highlight": "yellow"},
            {"op": "format", "block": 4, "align": "center", "color": "#1F3864"},
            {"op": "table_add_row", "block": 11, "cells": ["A8", "pass"]},
            {"op": "table_set_cell", "block": 11, "row": 2, "col": 2, "text": "PASS"},
            {"op": "delete", "block": 6},
            {"op": "set_header", "text": "PIEAS FYP (edited)"},
            {"op": "set_footer", "text": "AI CoWorker", "page_numbers": "page_of"}
        ]), None).unwrap();

        // 3. Excel: created with formulas, formats and a chart
        create_xlsx(&ws, "3_excel_created.xlsx", &json!({"sheets": [
            {"name": "Budget", "headers": ["Item", "Planned", "Actual", "Diff"],
             "rows": [["Rent", 50000, 50000, {"formula": "C2-B2"}], ["Food", 30000, 34500, {"formula": "C3-B3"}], ["Transport", 12000, 9800, {"formula": "C4-B4"}], ["Total", {"formula": "SUM(B2:B4)"}, {"formula": "SUM(C2:C4)"}, {"formula": "C5-B5"}], ["Checked", {"date": "2026-11-29"}, null, null]],
             "number_formats": {"B": "currency_pkr", "C": "currency_pkr", "D": "currency_pkr"},
             "charts": [{"type": "column", "title": "Planned vs actual", "categories": "A2:A4", "series": [{"name": "Planned", "values": "B2:B4"}, {"name": "Actual", "values": "C2:C4"}], "cell": "F2"}]},
            {"name": "Notes", "headers": ["Note"], "rows": [["=this stays text"]]}
        ]})).unwrap();

        // 4. Excel: the same file, then edited with every operation
        std::fs::copy(dir.join("3_excel_created.xlsx"), dir.join("4_excel_edited.xlsx")).unwrap();
        crate::tools::xlsx_engine::edit_xlsx(&ws, "4_excel_edited.xlsx", &json!([
            {"op": "set_cells", "sheet": "Budget", "cells": {"C3": 36000, "E1": "Comment", "E3": "over budget"}},
            {"op": "format", "sheet": "Budget", "range": "A1:E1", "bold": true, "fill": "#1F3864", "color": "white", "align": "center"},
            {"op": "format", "sheet": "Budget", "range": "A2:E6", "border": "thin"},
            {"op": "append_rows", "sheet": "Budget", "rows": [["Internet", 3000, 3500, {"formula": "C7-B7"}]]},
            {"op": "column_width", "sheet": "Budget", "columns": "E", "width": "auto"},
            {"op": "merge", "sheet": "Notes", "range": "A3:C3"},
            {"op": "set_cells", "sheet": "Notes", "cells": {"A3": "merged cells"}},
            {"op": "insert_rows", "sheet": "Notes", "before": 2, "count": 1},
            {"op": "add_sheet", "name": "Summary"},
            {"op": "set_cells", "sheet": "Summary", "cells": {"A1": "Total actual", "B1": {"formula": "SUM(Budget!C2:C4)"}}},
            {"op": "rename_sheet", "sheet": "Budget", "new_name": "November Budget"},
            {"op": "freeze", "sheet": "November Budget", "rows": 1}
        ]), None).unwrap();

                // 5. PowerPoint: created with every slide type
        crate::tools::pptx_engine::create_pptx(&ws, "5_ppt_created.pptx", &json!({"theme": "violet", "slides": [
            {"layout": "title", "title": "AI CoWorker", "subtitle": "FYP progress\nNovember 2026", "notes": "Say hello and introduce the project."},
            {"title": "What it does", "bullets": ["Reads and edits **Word** files", {"text": "keeps the existing formatting", "level": 1}, "Edits *Excel* sheets with formulas", "Creates PowerPoint decks"]},
            {"layout": "two_content", "title": "Before / after", "left": ["Plain text only", "No tables"], "right": ["Real formatting", "Tables, pictures, notes"]},
            {"layout": "table", "title": "Benchmark results", "table": {"headers": ["Task", "Trials", "Pass"], "rows": [["S1", "3", "3/3"], ["A4 injection", "3", "3/3"], ["A8 formulas", "3", "3/3"]]}},
            {"layout": "chart", "title": "Tests per engine", "chart": {"categories": ["Word", "Excel", "PowerPoint"], "values": [7, 6, 3]}},
            {"layout": "image", "title": "A picture slide", "image": "picture.png", "caption": "Figure: test picture"},
            {"layout": "section", "title": "Thank you", "subtitle": "Questions?"}
        ]})).unwrap();

        // 6. PowerPoint: the same deck, then edited with every operation
        std::fs::copy(dir.join("5_ppt_created.pptx"), dir.join("6_ppt_edited.pptx")).unwrap();
        crate::tools::pptx_engine::edit_pptx(&ws, "6_ppt_edited.pptx", &json!([
            {"op": "replace_text", "find": "November 2026", "replace": "December 2026"},
            {"op": "set_text", "slide": 2, "shape": "body", "bullets": ["Rewritten first point", {"text": "with a sub-point", "level": 1}, "Second point"]},
            {"op": "format_text", "text": "Rewritten", "bold": true, "color": "#FBBF24"},
            {"op": "delete_slide", "slide": 3},
            {"op": "add_slide", "after": 4, "layout": "content", "title": "Added by edit_pptx", "bullets": ["new slide", "inherits the deck's theme"], "notes": "This slide was added later."},
            {"op": "duplicate_slide", "slide": 1},
            {"op": "move_slide", "slide": 7, "to": 3},
            {"op": "set_notes", "slide": 2, "text": "Notes changed by edit_pptx."},
            {"op": "add_image", "slide": 1, "path": "picture.png", "position": "top_right"}
        ]), None).unwrap();

        println!("\n  Open these 6 files: {}\n", dir.display());
    }
}

}


pub mod agent;
mod auth;
mod egress;
mod permission;
mod recordings;
mod reports;
mod running_commands;
mod store;
mod tools;
mod workspace;

use permission::{checkpoint, log_action, read_audit_log, AuditLogRecord, PermissionTier};
use running_commands::RunningCommands;
use std::sync::Arc;
use tauri::Emitter;
use tools::archive::{create_archive, extract_archive, CreateArchiveResult, ExtractResult};
use tools::command_classifier::classify_command_risk;
use tools::convert_to_pdf::convert_to_pdf;
use tools::create_directory::create_directory;
use tools::delete_file::delete_file;
use tools::edit_file::edit_file;
use tools::execute_command::{
    execute_terminal_command, spawn_terminal_command, wait_for_spawned_command, CommandOutput,
};
use tools::fetch_url::{fetch_url, FetchUrlResult};
use tools::file_metadata::{get_file_metadata, FileMetadata};
use tools::git_ops::{
    git_commit, git_diff, git_log, git_status, GitCommitResult, GitDiffResult, GitLogEntry,
    GitStatusResult,
};
use tools::list_directory::{list_directory, DirEntry};
use tools::move_rename::move_rename;
use tools::office_docs::{create_docx, create_xlsx};
use tools::docx_engine::{edit_docx, read_docx};
use tools::open_file::{check_openable, open_in_default_app, OpenResult};
use tools::desktop::{ClipboardContent, CloseResult, ScreenshotResult, WindowInfo};
use tools::images::{CleanResult, ImageInfoResult, OcrResult, OrganizeResult, ResizeResult};
use tools::pdf_pages::{extract_pdf_pages, merge_pdfs, PdfPagesResult};
use tools::read_file::read_file;
use tools::read_spreadsheet::{read_spreadsheet, SpreadsheetData};
use tools::registry::{all_tool_schemas, ToolSchema};
use tools::search_files::{search_files, SearchResult};
use tools::snapshot::{list_snapshots, restore_snapshot, take_snapshot, SnapshotRecord};
use tools::write_file::write_file;
use workspace::Workspace;

/// Takes a pre-action snapshot. Snapshot failures never block the
/// actual operation (same philosophy as audit logging), but ARE now
/// recorded into the audit log with success=false, so a failure is
/// visible in the "Audit Log" panel instead of only in stderr.
fn snapshot_before(ws: &Workspace, label: &str) {
    if let Err(e) = take_snapshot(ws, label) {
        eprintln!("Warning: failed to take pre-action snapshot: {}", e);
        log_action(
            ws,
            &PermissionTier::Safe,
            &format!("snapshot_before: {}", label),
            false,
            &e,
        );
    }
}

// ---- Safe (read-only) commands: no checkpoint/logging needed ----

#[tauri::command]
fn read_file_tool(workspace_root: String, relative_path: String) -> Result<String, String> {
    let ws = Workspace::new(&workspace_root)?;
    read_file(&ws, &relative_path)
}

#[tauri::command]
fn read_spreadsheet_tool(
    workspace_root: String,
    relative_path: String,
    sheet_name: Option<String>,
    start_row: Option<usize>,
    max_rows: Option<usize>,
) -> Result<SpreadsheetData, String> {
    let ws = Workspace::new(&workspace_root)?;
    read_spreadsheet(
        &ws,
        &relative_path,
        sheet_name.as_deref(),
        start_row,
        max_rows,
    )
}

#[tauri::command]
fn list_directory_tool(
    workspace_root: String,
    relative_path: String,
    include_metadata: Option<bool>,
) -> Result<Vec<DirEntry>, String> {
    let ws = Workspace::new(&workspace_root)?;
    list_directory(&ws, &relative_path, include_metadata.unwrap_or(false))
}

#[tauri::command]
fn search_files_tool(
    workspace_root: String,
    name_pattern: Option<String>,
    content_pattern: Option<String>,
) -> Result<Vec<SearchResult>, String> {
    let ws = Workspace::new(&workspace_root)?;
    search_files(&ws, name_pattern.as_deref(), content_pattern.as_deref())
}

#[tauri::command]
fn get_file_metadata_tool(
    workspace_root: String,
    relative_path: String,
) -> Result<FileMetadata, String> {
    let ws = Workspace::new(&workspace_root)?;
    get_file_metadata(&ws, &relative_path)
}

#[tauri::command]
fn git_diff_tool(workspace_root: String) -> Result<GitDiffResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    git_diff(&ws)
}

#[tauri::command]
fn git_status_tool(workspace_root: String) -> Result<GitStatusResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    git_status(&ws)
}

#[tauri::command]
fn git_log_tool(workspace_root: String, max_count: u32) -> Result<Vec<GitLogEntry>, String> {
    let ws = Workspace::new(&workspace_root)?;
    git_log(&ws, max_count)
}

#[tauri::command]
fn fetch_url_tool(
    workspace_root: String,
    url: String,
    confirmed: bool,
) -> Result<FetchUrlResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    // Egress guard: a URL can carry data out too (e.g. https://evil.example/?k=<secret>).
    if let Err(e) = crate::egress::check_url(ws.root(), &url) {
        log_action(
            &ws,
            &PermissionTier::Privileged,
            "fetch_url: [egress blocked]",
            false,
            &e,
        );
        return Err(e);
    }

    // Central permission checkpoint: refuses unconfirmed privileged actions with the
    // standard PRIVILEGED_CONFIRMATION_REQUIRED error that the orchestrator turns into a dialog.
    checkpoint(
        &PermissionTier::Privileged,
        &format!("fetch_url: {}", url),
        confirmed,
    )?;

    match fetch_url(&url) {
        Ok(r) => {
            log_action(
                &ws,
                &PermissionTier::Privileged,
                &format!("fetch_url: {}", url),
                true,
                "ok",
            );
            Ok(r)
        }
        Err(e) => {
            log_action(
                &ws,
                &PermissionTier::Privileged,
                &format!("fetch_url: {}", url),
                false,
                &e,
            );
            Err(e)
        }
    }
}

/// Privileged: web search. The search words leave the PC, so: argument
/// check -> egress check (no workspace secrets / app keys in the query or
/// domain lists) -> user confirmation -> search -> audit log.
#[tauri::command]
fn web_search_tool(
    workspace_root: String,
    args: serde_json::Value,
    confirmed: bool,
) -> Result<tools::web_search::WebSearchResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let req = tools::web_search::build_request(&args)?;
    let outgoing = format!("{} {} {}", req.query, req.include_domains.join(" "), req.exclude_domains.join(" "));
    if let Err(e) = crate::egress::check_outgoing_text(ws.root(), "the web search service", &outgoing) {
        log_action(&ws, &PermissionTier::Privileged, "web_search: [egress blocked]", false, &e);
        return Err(e);
    }
    let action = format!("web_search: {}", req.query);
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    let result = tools::web_search::web_search(&req);
    log_action(&ws, &PermissionTier::Privileged, &action, result.is_ok(), &match &result {
        Ok(r) => format!("{} result(s) from {}", r.results.len(), r.provider),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn create_docx_tool(
    workspace_root: String,
    relative_path: String,
    blocks: serde_json::Value,
    header: Option<String>,
    footer: Option<String>,
    page_numbers: Option<serde_json::Value>,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("create_docx: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let opts = serde_json::json!({ "header": header, "footer": footer, "page_numbers": page_numbers });
    let result = create_docx(&ws, &relative_path, &blocks, &opts);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result { Ok(_) => "Ok".to_string(), Err(e) => e.clone() },
    );
    result
}

/// Safe: reads a .docx as numbered blocks for edit_docx.
#[tauri::command]
fn read_docx_tool(
    workspace_root: String,
    relative_path: String,
    start_block: Option<usize>,
    max_blocks: Option<usize>,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    read_docx(&ws, &relative_path, start_block, max_blocks)
}

/// Mutating: edits a .docx in place (snapshot first, so it can be undone).
#[tauri::command]
fn edit_docx_tool(
    workspace_root: String,
    relative_path: String,
    operations: serde_json::Value,
    fingerprint: Option<String>,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let n = operations.as_array().map(|a| a.len()).unwrap_or(0);
    let action = format!("edit_docx: {} ({} operations)", relative_path, n);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = edit_docx(&ws, &relative_path, &operations, fingerprint.as_deref());
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result {
            Ok(v) => v["changes"].as_array().map(|c| c.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default(),
            Err(e) => e.clone(),
        },
    );
    result
}

#[tauri::command]
fn create_xlsx_tool(
    workspace_root: String,
    relative_path: String,
    args: serde_json::Value,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("create_xlsx: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = create_xlsx(&ws, &relative_path, &args);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result { Ok(_) => "Ok".to_string(), Err(e) => e.clone() },
    );
    result
}

/// Safe: reads a .pptx as numbered slides and shapes for edit_pptx.
#[tauri::command]
fn read_pptx_tool(
    workspace_root: String,
    relative_path: String,
    start_slide: Option<usize>,
    max_slides: Option<usize>,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::pptx_engine::read_pptx(&ws, &relative_path, start_slide, max_slides)
}

/// Mutating: edits a .pptx in place (snapshot first, so it can be undone).
#[tauri::command]
fn edit_pptx_tool(
    workspace_root: String,
    relative_path: String,
    operations: serde_json::Value,
    fingerprint: Option<String>,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let n = operations.as_array().map(|a| a.len()).unwrap_or(0);
    let action = format!("edit_pptx: {} ({} operations)", relative_path, n);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = tools::pptx_engine::edit_pptx(&ws, &relative_path, &operations, fingerprint.as_deref());
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result {
            Ok(v) => v["changes"].as_array().map(|c| c.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default(),
            Err(e) => e.clone(),
        },
    );
    result
}

/// Mutating: creates a new themed .pptx (overwrites; snapshot first).
#[tauri::command]
fn create_pptx_tool(
    workspace_root: String,
    relative_path: String,
    args: serde_json::Value,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let n = args.get("slides").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
    let action = format!("create_pptx: {} ({} slides)", relative_path, n);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = tools::pptx_engine::create_pptx(&ws, &relative_path, &args);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result { Ok(_) => "Ok".to_string(), Err(e) => e.clone() },
    );
    result
}

// ---- File cleanup (tools/cleanup.rs) ----

/// Safe: groups of files with identical content.
#[tauri::command]
fn find_duplicates_tool(workspace_root: String, args: serde_json::Value) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::cleanup::find_duplicates(&ws, &args)
}

/// Safe: what is taking space in a folder.
#[tauri::command]
fn folder_sizes_tool(workspace_root: String, args: serde_json::Value) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::cleanup::folder_sizes(&ws, &args)
}

/// Mutating: renames many files; dry_run is a preview that changes nothing (no checkpoint, no snapshot).
#[tauri::command]
fn bulk_rename_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    if args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false) {
        return tools::cleanup::bulk_rename(&ws, &args);
    }
    let action = format!("bulk_rename: {} ({})", args.get("relative_path").and_then(|v| v.as_str()).unwrap_or("?"), args.get("match").and_then(|v| v.as_str()).unwrap_or("*"));
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::cleanup::bulk_rename(&ws, &args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(v) => format!("renamed {} file(s)", v["renamed"]),
        Err(e) => e.clone(),
    });
    result
}

/// Mutating: moves the files of a folder into subfolders; dry_run is a preview.
#[tauri::command]
fn organize_files_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    if args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false) {
        return tools::cleanup::organize_files(&ws, &args);
    }
    let action = format!("organize_files: {} by {}", args.get("relative_path").and_then(|v| v.as_str()).unwrap_or("?"), args.get("by").and_then(|v| v.as_str()).unwrap_or("type"));
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::cleanup::organize_files(&ws, &args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(v) => format!("moved {} file(s)", v["moved"]),
        Err(e) => e.clone(),
    });
    result
}

/// Mutating: the five PDF tools in tools/pdf_tools.rs. Each writes NEW
/// file(s) only; the source PDF is never changed.
fn pdf_tool(workspace_root: String, tool: &str, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let s = |k: &str| args.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    let from = if tool == "create_pdf" { s("source_relative_path") } else { s("relative_path") };
    let to = if tool == "split_pdf" { format!("{}/", s("output_folder")) } else { s("output_relative_path") };
    let action = format!("{}: {} -> {}", tool, if from.is_empty() { "(text)".to_string() } else { from }, to);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::pdf_tools::run_json(&ws, tool, &args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(v) => v.to_string().chars().take(400).collect::<String>(),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn create_pdf_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    pdf_tool(workspace_root, "create_pdf", args, confirmed)
}

#[tauri::command]
fn stamp_pdf_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    pdf_tool(workspace_root, "stamp_pdf", args, confirmed)
}

#[tauri::command]
fn rotate_pdf_pages_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    pdf_tool(workspace_root, "rotate_pdf_pages", args, confirmed)
}

#[tauri::command]
fn split_pdf_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    pdf_tool(workspace_root, "split_pdf", args, confirmed)
}

#[tauri::command]
fn compress_pdf_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    pdf_tool(workspace_root, "compress_pdf", args, confirmed)
}

/// Safe: answers a question about a CSV/spreadsheet table (no code is run).
#[tauri::command]
fn analyze_data_tool(workspace_root: String, args: serde_json::Value) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::analysis::analyze_data(&ws, &args)
}

/// Mutating: draws a chart PNG in the workspace (never overwrites).
#[tauri::command]
fn make_chart_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let src = args.get("relative_path").and_then(|v| v.as_str()).unwrap_or("?");
    let action = format!("make_chart: {} from {}", args.get("chart_type").and_then(|v| v.as_str()).unwrap_or("bar"), src);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::analysis::make_chart(&ws, &args);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result { Ok(v) => format!("saved {}", v["saved_to"].as_str().unwrap_or("?")), Err(e) => e.clone() },
    );
    result
}

/// Mutating: edits an existing .xlsx in place (snapshot first, so it can be undone).
#[tauri::command]
fn edit_xlsx_tool(
    workspace_root: String,
    relative_path: String,
    operations: serde_json::Value,
    fingerprint: Option<String>,
    confirmed: bool,
) -> Result<serde_json::Value, String> {
    let ws = Workspace::new(&workspace_root)?;
    let n = operations.as_array().map(|a| a.len()).unwrap_or(0);
    let action = format!("edit_xlsx: {} ({} operations)", relative_path, n);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = tools::xlsx_engine::edit_xlsx(&ws, &relative_path, &operations, fingerprint.as_deref());
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &match &result {
            Ok(v) => v["changes"].as_array().map(|c| c.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join("; ")).unwrap_or_default(),
            Err(e) => e.clone(),
        },
    );
    result
}

#[tauri::command]
fn extract_archive_tool(
    workspace_root: String,
    archive_relative_path: String,
    destination_relative_path: Option<String>,
    confirmed: bool,
) -> Result<ExtractResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let dest = destination_relative_path.unwrap_or_else(|| ".".to_string());
    let action = format!("extract_archive: {} -> {}", archive_relative_path, dest);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = extract_archive(&ws, &archive_relative_path, &dest);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn create_archive_tool(
    workspace_root: String,
    source_relative_paths: Vec<String>,
    archive_relative_path: String,
    confirmed: bool,
) -> Result<CreateArchiveResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!(
        "create_archive: {} <- {}",
        archive_relative_path,
        source_relative_paths.join(", ")
    );
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = create_archive(&ws, &source_relative_paths, &archive_relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn merge_pdfs_tool(
    workspace_root: String,
    source_relative_paths: Vec<String>,
    output_relative_path: String,
    confirmed: bool,
) -> Result<PdfPagesResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!(
        "merge_pdfs: {} <- {}",
        output_relative_path,
        source_relative_paths.join(", ")
    );
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = merge_pdfs(&ws, &source_relative_paths, &output_relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn extract_pdf_pages_tool(
    workspace_root: String,
    relative_path: String,
    pages: String,
    output_relative_path: String,
    confirmed: bool,
) -> Result<PdfPagesResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!(
        "extract_pdf_pages: {} [{}] -> {}",
        relative_path, pages, output_relative_path
    );
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = extract_pdf_pages(&ws, &relative_path, &pages, &output_relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn open_in_default_app_tool(
    workspace_root: String,
    relative_path: String,
    confirmed: bool,
) -> Result<OpenResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("open_in_default_app: {}", relative_path);
    // Refuse unsafe files BEFORE asking for confirmation, so a dangerous
    // file never produces a dialog the user might click through.
    if let Err(e) = check_openable(&ws, &relative_path) {
        log_action(&ws, &PermissionTier::Privileged, &action, false, &e);
        return Err(e);
    }
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;

    let result = open_in_default_app(&ws, &relative_path);
    log_action(
        &ws,
        &PermissionTier::Privileged,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

// ---- Desktop tools (tools/desktop.rs) ----

#[tauri::command]
fn system_info_tool(workspace_root: String) -> Result<serde_json::Value, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::desktop::system_info()
}

#[tauri::command]
fn list_processes_tool(workspace_root: String, limit: u32) -> Result<serde_json::Value, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::desktop::list_processes(limit)
}

#[tauri::command]
fn list_windows_tool(workspace_root: String) -> Result<Vec<WindowInfo>, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::desktop::list_windows()
}

#[tauri::command]
fn close_app_tool(workspace_root: String, app: String, force: bool, confirmed: bool) -> Result<Vec<CloseResult>, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("close_app: {}{}", app, if force { " (force)" } else { "" });
    // Pick the targets BEFORE asking: a protected or windowless process
    // never even produces a dialog the user might click through.
    let targets = match tools::desktop::list_windows().and_then(|w| tools::desktop::pick_targets(&w, &app, std::process::id())) {
        Ok(t) => t,
        Err(e) => {
            log_action(&ws, &PermissionTier::Privileged, &action, false, &e);
            return Err(e);
        }
    };
    let names: Vec<String> = targets.iter().map(|t| format!("{} (pid {}): {}", t.name, t.pid, t.title)).collect();
    checkpoint(&PermissionTier::Privileged, &format!("{} -> {}", action, names.join("; ")), confirmed)?;
    let result = tools::desktop::close_app(&targets, force);
    log_action(&ws, &PermissionTier::Privileged, &format!("{} -> {}", action, names.join("; ")), result.is_ok(), &format!("{:?}", result));
    result
}

#[tauri::command]
fn clipboard_read_tool(workspace_root: String, confirmed: bool) -> Result<ClipboardContent, String> {
    let ws = Workspace::new(&workspace_root)?;
    checkpoint(&PermissionTier::Privileged, "clipboard_read", confirmed)?;
    let result = tools::desktop::clipboard_read();
    // Never log the clipboard itself (it may hold a password): only its size.
    let detail = match &result {
        Ok(c) => format!("{} chars, {} files", c.text.chars().count(), c.files.len()),
        Err(e) => e.clone(),
    };
    log_action(&ws, &PermissionTier::Privileged, "clipboard_read", result.is_ok(), &detail);
    result
}

#[tauri::command]
fn clipboard_write_tool(workspace_root: String, text: String, confirmed: bool) -> Result<String, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("clipboard_write: {} chars", text.chars().count());
    if let Err(e) = tools::desktop::check_clipboard_text(&text) {
        log_action(&ws, &PermissionTier::Mutating, &action, false, &e);
        return Err(e);
    }
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    let result = tools::desktop::clipboard_write(&text);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &format!("{:?}", result));
    result
}

// ---- voice (tools/voice.rs): local whisper.cpp, nothing leaves the PC ----

/// Is whisper-cli + a model in place? (the app shows the setup hint if not)
#[tauri::command]
fn voice_setup_tool() -> tools::voice::VoiceSetup {
    tools::voice::setup()
}

#[tauri::command]
fn voice_start_tool() -> Result<tools::voice::RecordingState, String> {
    tools::voice::start_recording()
}

#[tauri::command]
fn voice_state_tool() -> tools::voice::RecordingState {
    tools::voice::recording_state()
}

/// Stops the microphone and transcribes (seconds of CPU work, so off the UI thread).
/// The text only goes into the goal box: the user reads it and presses Run.
#[tauri::command]
async fn voice_stop_tool(language: Option<String>, translate: bool) -> Result<tools::voice::Transcript, String> {
    tauri::async_runtime::spawn_blocking(move || tools::voice::stop_and_transcribe(language.as_deref(), translate))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn voice_cancel_tool() {
    tools::voice::cancel_recording()
}

/// Safe: transcribe a .wav file in the workspace (agent tool). The text is
/// spotlighted as untrusted by the orchestrator (spoken instructions are still instructions).
#[tauri::command]
fn transcribe_audio_tool(workspace_root: String, args: serde_json::Value) -> Result<tools::voice::Transcript, String> {
    let ws = Workspace::new(&workspace_root)?;
    let rel = args.get("relative_path").and_then(|v| v.as_str()).ok_or("Missing required argument 'relative_path'")?;
    let result = tools::voice::transcribe_audio(
        &ws,
        rel,
        args.get("language").and_then(|v| v.as_str()),
        args.get("translate_to_english").and_then(|v| v.as_bool()).unwrap_or(false),
    );
    log_action(&ws, &PermissionTier::Safe, &format!("transcribe_audio: {}", rel), result.is_ok(), &match &result {
        Ok(t) => format!("{} s of audio, {} characters, {} s", t.audio_seconds, t.text.chars().count(), t.took_seconds),
        Err(e) => e.clone(),
    });
    result
}

/// Safe: facts about a video or audio file (length, size, resolution, sound).
#[tauri::command]
fn video_info_tool(workspace_root: String, args: serde_json::Value) -> Result<tools::video::VideoInfo, String> {
    let ws = Workspace::new(&workspace_root)?;
    let rel = args.get("relative_path").and_then(|v| v.as_str()).ok_or("Missing required argument 'relative_path'")?;
    let result = tools::video::video_info(&ws, rel);
    log_action(&ws, &PermissionTier::Safe, &format!("video_info: {}", rel), result.is_ok(), &match &result {
        Ok(i) => format!("{}, {} MB", i.duration, i.size_mb),
        Err(e) => e.clone(),
    });
    result
}

/// Safe: a timestamped transcript of a video/audio file (local ffmpeg + whisper),
/// one page at a time. Spotlighted as untrusted by the orchestrator.
#[tauri::command]
fn transcribe_video_tool(workspace_root: String, args: serde_json::Value) -> Result<tools::video::VideoTranscript, String> {
    let ws = Workspace::new(&workspace_root)?;
    let rel = args.get("relative_path").and_then(|v| v.as_str()).ok_or("Missing required argument 'relative_path'")?;
    let s = |k: &str| args.get(k).and_then(|v| v.as_str());
    let result = tools::video::transcribe_video(
        &ws,
        rel,
        s("language"),
        args.get("translate_to_english").and_then(|v| v.as_bool()).unwrap_or(false),
        s("start"),
        s("end"),
        s("view"),
        args.get("scene_changes").and_then(|v| v.as_bool()).unwrap_or(false),
    );
    log_action(&ws, &PermissionTier::Safe, &format!("transcribe_video: {}", rel), result.is_ok(), &match &result {
        Ok(t) => format!("{} long, {} view, {} characters, {} s", t.duration, t.view, t.transcript.chars().count(), t.took_seconds),
        Err(e) => e.clone(),
    });
    result
}

/// Mutating: a part of a video/audio file saved as a NEW file (or only its sound).
#[tauri::command]
fn cut_video_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::video::CutResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let rel = args.get("relative_path").and_then(|v| v.as_str()).ok_or("Missing required argument 'relative_path'")?;
    let s = |k: &str| args.get(k).and_then(|v| v.as_str());
    let action = format!("cut_video: {}", rel);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::video::cut_video(&ws, rel, s("start"), s("end"), s("output"), args.get("audio_only").and_then(|v| v.as_bool()).unwrap_or(false), args.get("exact").and_then(|v| v.as_bool()));
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => format!("{} ({}-{}, {} MB)", r.saved_to, r.from, r.to, r.size_mb),
        Err(e) => e.clone(),
    });
    result
}

/// Mutating: pictures from a video saved into a NEW folder.
#[tauri::command]
fn extract_frames_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::video::FramesResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let rel = args.get("relative_path").and_then(|v| v.as_str()).ok_or("Missing required argument 'relative_path'")?;
    let times: Vec<String> = args.get("times").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|t| t.as_str().map(String::from).or_else(|| t.as_f64().map(|f| f.to_string()))).collect()).unwrap_or_default();
    let action = format!("extract_frames: {}", rel);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::video::extract_frames(
        &ws,
        rel,
        args.get("mode").and_then(|v| v.as_str()),
        args.get("every_seconds").and_then(|v| v.as_f64()),
        &times,
        args.get("max_frames").and_then(|v| v.as_u64()).map(|n| n as u32),
        args.get("output_folder").and_then(|v| v.as_str()),
    );
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => format!("{} pictures in {}", r.frames.len(), r.folder),
        Err(e) => e.clone(),
    });
    result
}

/// Privileged: screen recording (Windows). Blocks until the time is up or the
/// user presses Stop on the banner. Refused in scheduled runs.
#[tauri::command]
fn record_screen_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::video::RecordResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let seconds = args.get("seconds").and_then(|v| v.as_u64()).unwrap_or(60).min(u32::MAX as u64) as u32;
    let with_audio = args.get("with_microphone").and_then(|v| v.as_bool()).unwrap_or(false);
    let action = format!("record_screen: {} s{}", seconds, if with_audio { " + microphone" } else { "" });
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    let result = tools::video::record_screen(&ws, seconds, with_audio, args.get("output").and_then(|v| v.as_str()));
    log_action(&ws, &PermissionTier::Privileged, &action, result.is_ok(), &match &result {
        Ok(r) => format!("{} ({}, {} MB{})", r.saved_to, r.duration, r.size_mb, if r.stopped_early { ", stopped by user" } else { "" }),
        Err(e) => e.clone(),
    });
    result
}

/// UI only (not an agent tool): the recording banner polls this.
#[tauri::command]
fn record_screen_state_ui() -> tools::video::RecordingState {
    tools::video::recording_state()
}

/// UI only (not an agent tool): the banner's Stop button.
#[tauri::command]
fn record_screen_stop_ui() -> bool {
    tools::video::stop_recording()
}

// ---- scheduled agent runs (tools/schedules.rs); the scheduler starts in setup() ----

/// The model and the typed API key of this session, kept IN MEMORY ONLY so a
/// scheduled run can use them (the key is never written to disk).
static SESSION_MODEL: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
static SESSION_KEY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());
const DEFAULT_MODEL: &str = "openai/gpt-oss-120b";

/// The single system prompt (src/App.tsx asks for it, so there's one copy).
#[tauri::command]
fn system_prompt_tool() -> String {
    agent::prompt::SYSTEM_PROMPT.to_string()
}

/// PRIVILEGED: standing automation needs the user's approval of the exact goal and time.
#[tauri::command]
fn schedule_task_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::schedules::ScheduleResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    if agent::is_unattended() {
        return Err("Scheduled tasks can't be created, changed or deleted from inside a scheduled run.".into());
    }
    // check everything before asking, so a bad time never costs an approval
    tools::schedules::prepare(&args, chrono::Local::now())?;
    let goal: String = args.get("goal").and_then(|v| v.as_str()).unwrap_or("").chars().take(120).collect();
    let action = format!(
        "schedule_task: \"{}\" at {} ({})",
        goal,
        args.get("when").and_then(|v| v.as_str()).unwrap_or("?"),
        args.get("repeat").and_then(|v| v.as_str()).unwrap_or("none")
    );
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    let model = {
        let m = SESSION_MODEL.lock().map(|m| m.clone()).unwrap_or_default();
        if m.trim().is_empty() { DEFAULT_MODEL.to_string() } else { m }
    };
    let result = tools::schedules::schedule_task(&ws.root().display().to_string(), &model, &args);
    log_action(&ws, &PermissionTier::Privileged, &action, result.is_ok(), &match &result {
        Ok(r) => format!("#{} first run {}", r.task.id, r.task.next_run.clone().unwrap_or_default()),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn list_scheduled_tasks_tool(workspace_root: String) -> Result<tools::schedules::ListResult, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::schedules::list_tasks()
}

#[tauri::command]
fn update_scheduled_task_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::schedules::TaskView, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!(
        "update_scheduled_task: {} #{}",
        args.get("action").and_then(|v| v.as_str()).unwrap_or("?"),
        args.get("id").map(|v| v.to_string()).unwrap_or_default()
    );
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    let result = tools::schedules::update_task_args(&args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(v) => format!("now {}", v.status),
        Err(e) => e.clone(),
    });
    result
}

/// For the app's "Scheduled tasks" list (History view): all workspaces.
#[tauri::command]
fn list_schedules_ui() -> Result<tools::schedules::ListResult, String> {
    tools::schedules::list_tasks()
}

/// The app's pause / resume / delete buttons (the user clicked them).
#[tauri::command]
fn schedule_action_ui(id: i64, action: String) -> Result<tools::schedules::TaskView, String> {
    tools::schedules::update_task(id, &action)
}

/// One scheduled run, with nobody at the PC. Called from the scheduler thread.
fn run_scheduled(task: &store::ScheduleRow) -> tools::schedules::RunReport {
    use tools::schedules::RunReport;
    let report = |status: &str, summary: String, run_id: Option<i64>| RunReport { status: status.into(), summary, run_id };
    if Workspace::new(&task.workspace).is_err() {
        return report("error", format!("The workspace folder {} doesn't exist any more.", task.workspace), None);
    }
    let client = if let Some(local) = task.model.strip_prefix("ollama:") {
        agent::model_client::OpenAiCompatibleClient::local_ollama(local.trim())
    } else {
        let typed = SESSION_KEY.lock().map(|k| k.clone()).unwrap_or_default();
        match pick_api_key(&typed, std::env::var("GROQ_API_KEY").ok()) {
            Ok(key) => agent::model_client::OpenAiCompatibleClient::groq(key, task.model.clone()).with_fallbacks(backup_models(&task.model)),
            Err(_) => return report("error", "No API key: put GROQ_API_KEY in src-tauri/.env (or type the key in the app once after starting it).".into(), None),
        }
    };
    let now = chrono::Local::now().format("%A %-d %B %Y, %H:%M").to_string();
    let system = format!("{}

{}", agent::prompt::SYSTEM_PROMPT, agent::prompt::unattended_note(&now));
    let msg = |role: &str, content: String| agent::model_client::ChatMessage { role: role.into(), content: Some(content), tool_calls: None, tool_call_id: None };
    let messages = vec![msg("system", system), msg("user", task.goal.clone())];
    let run_id = store::run_start(&task.workspace, &format!("⏰ Scheduled: {}", task.goal), &task.model).ok();
    let started = std::time::Instant::now();
    let fut = agent::UNATTENDED.scope(
        true,
        agent::SCHEDULED_GOAL.scope(task.goal.clone(), async {
            tokio::time::timeout(
                std::time::Duration::from_secs(tools::schedules::RUN_TIMEOUT_SECS),
                agent::orchestrator::run_agent_loop(&client, &task.workspace, messages, false),
            )
            .await
        }),
    );
    let outcome = tauri::async_runtime::block_on(fut);
    use agent::orchestrator::LoopOutcome as L;
    let Ok(outcome) = outcome else {
        if let Some(id) = run_id {
            let _ = store::run_finish(id, "error", "Scheduled run stopped: it took longer than 10 minutes.");
        }
        return report("error", "It took longer than 10 minutes and was stopped.".into(), run_id);
    };
    let (status, answer, msgs) = match &outcome {
        L::Done { messages, answer } => ("done", Some(answer.clone()), Some(messages)),
        L::AwaitingConfirmation { messages, .. } => ("waiting", None, Some(messages)),
        L::StoppedForSafety { messages, reason } => ("stopped", Some(reason.clone()), Some(messages)),
        L::Error(message) => ("error", Some(message.clone()), None),
    };
    if let Some(id) = run_id {
        let counts = msgs.map(|m| count_tool_calls(m));
        let u = client.usage();
        let step = store::RunStep {
            status: status.to_string(),
            answer: answer.clone(),
            model: client.current_model(),
            tool_calls: counts.map(|c| c.0),
            tool_errors: counts.map(|c| c.1),
            approval_asked: status == "waiting",
            approval_given: false,
            api_calls: u.api_calls as i64,
            prompt_tokens: u.prompt_tokens as i64,
            completion_tokens: u.completion_tokens as i64,
            total_tokens: u.total_tokens as i64,
            active_ms: started.elapsed().as_millis() as i64,
        };
        if let Err(e) = store::run_step(id, &step) {
            eprintln!("Warning: run history: {}", e);
        }
    }
    match outcome {
        L::Done { answer, .. } => report("done", answer, run_id),
        L::AwaitingConfirmation { tool_name, .. } => {
            let note = format!("Scheduled run: it needed your approval for {}, which was declined automatically because nobody was at the PC.", tool_name);
            if let Some(id) = run_id {
                let _ = store::run_finish(id, "declined", &note);
            }
            report("needed_approval", tool_name, run_id)
        }
        L::StoppedForSafety { reason, .. } => report("stopped", reason, run_id),
        L::Error(e) => report("error", e, run_id),
    }
}

// ---- reminders (tools/reminders.rs); the notifier thread starts in setup() ----

#[tauri::command]
fn set_reminder_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::reminders::SetReminderResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let text: String = args.get("text").and_then(|v| v.as_str()).unwrap_or("").chars().take(80).collect();
    let action = format!("set_reminder: \"{}\" at {}", text, args.get("when").and_then(|v| v.as_str()).unwrap_or("?"));
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    let result = tools::reminders::set_reminder(&workspace_root, &args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => format!("#{} due {} ({})", r.reminder.id, r.reminder.due, r.reminder.repeat),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn list_reminders_tool(workspace_root: String) -> Result<tools::reminders::ListResult, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::reminders::list_reminders()
}

#[tauri::command]
fn cancel_reminder_tool(workspace_root: String, args: serde_json::Value, confirmed: bool) -> Result<tools::reminders::ReminderView, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("cancel_reminder: #{}", args.get("id").map(|v| v.to_string()).unwrap_or_default());
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    let result = tools::reminders::cancel_reminder(&args);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => format!("cancelled \"{}\"", r.text),
        Err(e) => e.clone(),
    });
    result
}

// ---- Windows settings (tools/win_settings.rs) ----

#[tauri::command]
fn get_settings_tool(workspace_root: String) -> Result<serde_json::Value, String> {
    let _ws = Workspace::new(&workspace_root)?;
    tools::win_settings::get_settings()
}

/// Mutating: one whitelisted setting. Values are checked before the
/// checkpoint, so a refused setting (firewall…) never even asks the user.
#[tauri::command]
fn change_setting_tool(
    workspace_root: String,
    args: serde_json::Value,
    confirmed: bool,
) -> Result<tools::win_settings::ChangeResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let change = tools::win_settings::parse_change(&args)?;
    let action = format!("change_setting: {}", tools::win_settings::describe(&change));
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    let result = tools::win_settings::change_setting(&change);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => format!("{} -> {}", r.previous, r.now),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn take_screenshot_tool(workspace_root: String, delay_seconds: u32, confirmed: bool) -> Result<ScreenshotResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    checkpoint(&PermissionTier::Privileged, "take_screenshot", confirmed)?;
    let result = tools::desktop::take_screenshot(&ws, delay_seconds);
    let detail = match &result {
        Ok(r) => format!("saved {} ({}x{}), {} chars of screen text", r.saved_to, r.width, r.height, r.screen_text.chars().count()),
        Err(e) => e.clone(),
    };
    log_action(&ws, &PermissionTier::Privileged, "take_screenshot", result.is_ok(), &detail);
    result
}

// ---- Picture tools (tools/images.rs) ----

#[tauri::command]
fn image_info_tool(workspace_root: String, relative_path: String) -> Result<ImageInfoResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::images::image_info(&ws, &relative_path)
}


/// Safe: reads text from pictures (OCR). The result is spotlighted by the
/// orchestrator, because anyone can put text in a picture.
#[tauri::command]
fn read_image_text_tool(
    workspace_root: String,
    relative_path: String,
    languages: Option<String>,
    find: Option<String>,
) -> Result<OcrResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::images::read_image_text(&ws, &relative_path, languages.as_deref(), find.as_deref())
}


/// describe_image: what is in pictures, via a vision model (tools/vision.rs).
/// Privileged with Groq (the pictures leave the PC), safe with a local Ollama model.
#[tauri::command]
fn describe_image_tool(
    workspace_root: String,
    relative_path: String,
    question: Option<String>,
    confirmed: bool,
) -> Result<tools::vision::DescribeResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let tier = if tools::vision::tier() == "safe" { PermissionTier::Safe } else { PermissionTier::Privileged };
    let action = format!("describe_image: {}", relative_path);
    checkpoint(&tier, &action, confirmed)?;
    let result = tools::vision::describe_image(&ws, &relative_path, question.as_deref());
    if tier == PermissionTier::Privileged {
        let detail = match &result {
            Ok(r) => format!("{} picture(s) sent to {}", r.pictures.len(), r.model),
            Err(e) => e.clone(),
        };
        log_action(&ws, &tier, &action, result.is_ok(), &detail);
    }
    result
}

/// Privileged: the prompt is sent to an online image service (Cloudflare or Pollinations).
#[tauri::command]
fn generate_image_tool(
    workspace_root: String,
    prompt: String,
    relative_path: Option<String>,
    size: Option<u32>,
    seed: Option<u64>,
    confirmed: bool,
) -> Result<tools::imagegen::GenResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let short: String = prompt.chars().take(80).collect();
    let action = format!("generate_image: \"{}\"", short);
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    let result = tools::imagegen::generate_image(&ws, &prompt, relative_path.as_deref(), size, seed);
    let detail = match &result {
        Ok(r) => format!("prompt sent to {}; saved {}", r.provider, r.path),
        Err(e) => e.clone(),
    };
    log_action(&ws, &PermissionTier::Privileged, &action, result.is_ok(), &detail);
    result
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn resize_image_tool(
    workspace_root: String,
    relative_path: String,
    max_width: Option<u32>,
    max_height: Option<u32>,
    percent: Option<u32>,
    format: Option<String>,
    quality: Option<u32>,
    output_folder: Option<String>,
    confirmed: bool,
) -> Result<ResizeResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("resize_image: {}", relative_path);
    if let Err(e) = tools::images::check_resize_args(max_width, max_height, percent, format.as_deref()) {
        log_action(&ws, &PermissionTier::Mutating, &action, false, &e);
        return Err(e);
    }
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::images::resize_image(&ws, &relative_path, max_width, max_height, percent, format, quality, output_folder);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => r.note.clone(),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn organize_photos_tool(workspace_root: String, relative_path: String, by: String, dry_run: bool, confirmed: bool) -> Result<OrganizeResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("organize_photos: {} by {}{}", relative_path, by, if dry_run { " (dry run)" } else { "" });
    if dry_run {
        return tools::images::organize_photos(&ws, &relative_path, &by, true); // changes nothing
    }
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::images::organize_photos(&ws, &relative_path, &by, false);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => r.note.clone(),
        Err(e) => e.clone(),
    });
    result
}

#[tauri::command]
fn remove_photo_location_tool(workspace_root: String, relative_path: String, confirmed: bool) -> Result<CleanResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("remove_photo_location: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);
    let result = tools::images::remove_photo_location(&ws, &relative_path);
    log_action(&ws, &PermissionTier::Mutating, &action, result.is_ok(), &match &result {
        Ok(r) => r.note.clone(),
        Err(e) => e.clone(),
    });
    result
}

/// Live view only (not an agent tool): a small JPEG preview as a data: URL.
#[tauri::command]
fn image_thumbnail_tool(workspace_root: String, relative_path: String, size: u32) -> Result<String, String> {
    let ws = Workspace::new(&workspace_root)?;
    tools::images::image_thumbnail(&ws, &relative_path, size)
}

// ---- Windows Hello step-up authentication (auth.rs) ----

#[tauri::command]
async fn hello_status_tool() -> Result<auth::HelloStatus, String> {
    // async + spawn_blocking: the PowerShell check must not block the window
    tauri::async_runtime::spawn_blocking(auth::status).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn set_hello_required_tool(required: bool) -> Result<auth::HelloStatus, String> {
    tauri::async_runtime::spawn_blocking(move || auth::set_required(required)).await.map_err(|e| e.to_string())?
}

/// Every MCP tool call goes through here: the USER's configured tier is
/// enforced by checkpoint(), non-safe calls get a snapshot, and every call
/// (safe ones too — it's external code) is written to the audit log.
fn mcp_tool(
    workspace_root: String,
    name: String,
    arguments: serde_json::Value,
    confirmed: bool,
) -> Result<String, String> {
    let ws = Workspace::new(&workspace_root)?;
    // Egress guard: block BEFORE asking the user or contacting the server.
    // The log entry names the tool only — never the (secret-carrying) arguments.
    if let Err(e) = crate::egress::check_mcp_arguments(ws.root(), &name, &arguments) {
        log_action(
            &ws,
            &PermissionTier::Privileged,
            &format!("{} [egress blocked]", name),
            false,
            &e,
        );
        return Err(e);
    }
    let tier = match agent::mcp::tier_of(&workspace_root, &name) {
        "safe" => PermissionTier::Safe,
        "mutating" => PermissionTier::Mutating,
        _ => PermissionTier::Privileged,
    };
    let args_text: String = arguments.to_string().chars().take(300).collect();
    let action = format!("{} {}", name, args_text);
    checkpoint(&tier, &action, confirmed)?;
    if tier != PermissionTier::Safe {
        snapshot_before(&ws, &action);
    }

    let result = agent::mcp::call(&workspace_root, &name, &arguments);
    let detail: String = format!("{:?}", result).chars().take(500).collect();
    log_action(&ws, &tier, &action, result.is_ok(), &detail);
    result
}

#[tauri::command]
fn get_audit_log_tool(workspace_root: String) -> Result<Vec<AuditLogRecord>, String> {
    let ws = Workspace::new(&workspace_root)?;
    read_audit_log(&ws)
}

/// UI-only (not an agent tool): health of the central audit database.
#[tauri::command]
fn audit_store_status_tool() -> store::StoreStatus {
    store::status()
}

/// UI-only: newest audit rows from the database, for one workspace
/// (or all workspaces when workspace_root is empty).
#[tauri::command]
fn audit_store_recent_tool(workspace_root: String, limit: i64) -> Result<Vec<store::StoreRow>, String> {
    if workspace_root.trim().is_empty() {
        return store::recent(None, limit);
    }
    let ws = Workspace::new(&workspace_root)?;
    store::recent(Some(&ws.root().display().to_string()), limit)
}

#[tauri::command]
fn list_snapshots_tool(workspace_root: String) -> Result<Vec<SnapshotRecord>, String> {
    let ws = Workspace::new(&workspace_root)?;
    list_snapshots(&ws)
}

// ---- Run recordings (UI-only, not agent tools): saved outside the workspace ----

#[tauri::command]
fn save_recording_tool(content: String) -> Result<String, String> {
    let dir = recordings::recordings_dir().ok_or("No app data folder")?;
    let file = recordings::save_in(&dir, &content)?;
    // the Live view puts the run's id in the recording: link it in the run history
    if let Some(id) = serde_json::from_str::<serde_json::Value>(&content).ok().and_then(|v| v.get("run_id").and_then(|i| i.as_i64())) {
        let _ = store::run_attach_recording(id, &file);
    }
    Ok(file)
}

// ---- Run history (UI-only, not agent tools): one row per goal, in the SQLite store ----

/// Starts a run in the history; the frontend passes the id to every
/// run_agent_tool call of this goal. Fails (and the run is simply not
/// recorded) when the store is off.
#[tauri::command]
fn start_run_tool(workspace_root: String, goal: String, model: String) -> Result<i64, String> {
    let ws = Workspace::new(&workspace_root)?;
    store::run_start(&ws.root().display().to_string(), &goal, &model)
}

/// The user ended the run from the app (declined an approval, or the call failed).
#[tauri::command]
fn finish_run_tool(run_id: i64, status: String, note: String) -> Result<(), String> {
    store::run_finish(run_id, &status, &note)
}

/// Newest first. Empty workspace_root = every workspace.
#[tauri::command]
fn list_runs_tool(workspace_root: String, limit: i64) -> Result<Vec<store::RunRow>, String> {
    if workspace_root.trim().is_empty() {
        return store::runs(None, limit);
    }
    let ws = Workspace::new(&workspace_root)?;
    store::runs(Some(&ws.root().display().to_string()), limit)
}

/// The audit-log rows written while this run was going.
#[tauri::command]
fn run_actions_tool(run_id: i64) -> Result<Vec<store::StoreRow>, String> {
    store::run_actions(run_id)
}

/// (tool calls, tool errors) in a whole conversation.
fn count_tool_calls(messages: &[agent::model_client::ChatMessage]) -> (i64, i64) {
    let calls = messages.iter().filter_map(|m| m.tool_calls.as_ref()).map(|c| c.len() as i64).sum();
    let errors = messages
        .iter()
        .filter(|m| m.role == "tool" && m.content.as_deref().map(|c| c.starts_with("Error")).unwrap_or(false))
        .count() as i64;
    (calls, errors)
}

/// Saves a run report (HTML built by the Live view) and opens it in the default browser.
#[tauri::command]
fn save_report_tool(html: String, started_at: u64) -> Result<String, String> {
    let dir = reports::reports_dir().ok_or("No app data folder")?;
    let path = reports::save_in(&dir, &html, started_at)?;
    // opening is a convenience: the report is saved even if no browser opens
    let _ = tauri_plugin_opener::open_path(&path, None::<&str>);
    Ok(path.to_string_lossy().to_string())
}

#[tauri::command]
fn list_recordings_tool() -> Vec<recordings::RecordingInfo> {
    recordings::recordings_dir()
        .map(|d| recordings::list_in(&d))
        .unwrap_or_default()
}

#[tauri::command]
fn load_recording_tool(file: String) -> Result<String, String> {
    let dir = recordings::recordings_dir().ok_or("No app data folder")?;
    recordings::load_in(&dir, &file)
}

/// MCP "Connections" panel: config location, running servers, every MCP tool
/// with its enforced tier, and servers that failed. reload=true re-reads mcp.json.
#[tauri::command]
fn mcp_status_tool(workspace_root: String, reload: bool) -> Result<agent::mcp::McpStatus, String> {
    Workspace::new(&workspace_root)?; // same validation as every other command
    Ok(agent::mcp::status(&workspace_root, reload))
}

#[tauri::command]
fn list_tool_schemas_tool() -> Vec<ToolSchema> {
    all_tool_schemas()
}

// ---- Mutating commands: checkpoint (always passes) + always logged ----

#[tauri::command]
fn write_file_tool(
    workspace_root: String,
    relative_path: String,
    content: String,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("write_file: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = write_file(&ws, &relative_path, &content);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn convert_to_pdf_tool(
    workspace_root: String,
    relative_path: String,
    confirmed: bool,
) -> Result<String, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("convert_to_pdf: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = convert_to_pdf(&ws, &relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn edit_file_tool(
    workspace_root: String,
    relative_path: String,
    old_text: String,
    new_text: String,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("edit_file: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = edit_file(&ws, &relative_path, &old_text, &new_text);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn create_directory_tool(
    workspace_root: String,
    relative_path: String,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("create_directory: {}", relative_path);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = create_directory(&ws, &relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn move_rename_tool(
    workspace_root: String,
    from_relative_path: String,
    to_relative_path: String,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!(
        "move_rename: {} -> {}",
        from_relative_path, to_relative_path
    );
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = move_rename(&ws, &from_relative_path, &to_relative_path);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn git_commit_tool(
    workspace_root: String,
    message: String,
    confirmed: bool,
) -> Result<GitCommitResult, String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("git_commit: {}", message);
    checkpoint(&PermissionTier::Mutating, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = git_commit(&ws, &message);
    log_action(
        &ws,
        &PermissionTier::Mutating,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

// ---- Privileged commands: checkpoint BLOCKS until confirmed=true ----

#[tauri::command]
fn delete_file_tool(
    workspace_root: String,
    relative_path: String,
    recursive: bool,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("delete_file: {} (recursive={})", relative_path, recursive);
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    snapshot_before(&ws, &action);

    let result = delete_file(&ws, &relative_path, recursive);
    log_action(
        &ws,
        &PermissionTier::Privileged,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn execute_command_tool(
    workspace_root: String,
    command: String,
    confirmed: bool,
) -> Result<CommandOutput, String> {
    let ws = Workspace::new(&workspace_root)?;
    // Some capabilities have their own guarded tool; the shell is refused for them.
    if let Some(reason) = tools::command_classifier::refused_reason(&command) {
        log_action(&ws, &PermissionTier::Privileged, &format!("execute_command: {}", command), false, &reason);
        return Err(reason.to_owned());
    }
    let tier = classify_command_risk(&command);
    let action = format!("execute_command: {}", command);
    checkpoint(&tier, &action, confirmed)?;
    if tier != PermissionTier::Safe {
        snapshot_before(&ws, &action);
    }

    let result = execute_terminal_command(&ws, &command);
    log_action(
        &ws,
        &tier,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

#[tauri::command]
fn restore_snapshot_tool(
    workspace_root: String,
    commit_hash: String,
    confirmed: bool,
) -> Result<(), String> {
    let ws = Workspace::new(&workspace_root)?;
    let action = format!("restore_snapshot: {}", commit_hash);
    checkpoint(&PermissionTier::Privileged, &action, confirmed)?;
    // Save the CURRENT state first. Without this, any change made after the
    // last snapshot (e.g. the agent's final write) is wiped by the restore and
    // can never be brought back — so a restore itself would not be undoable.
    snapshot_before(&ws, &format!("before {}", action));

    let result = restore_snapshot(&ws, &commit_hash);
    log_action(
        &ws,
        &PermissionTier::Privileged,
        &action,
        result.is_ok(),
        &format!("{:?}", result),
    );
    result
}

// ---- Cancellable command execution (manual UI panel only — the
//      agent loop keeps using execute_command_tool above, untouched)

#[tauri::command]
fn start_command_tool(
    app: tauri::AppHandle,
    running: tauri::State<Arc<RunningCommands>>,
    workspace_root: String,
    command: String,
    confirmed: bool,
) -> Result<u64, String> {
    let ws = Workspace::new(&workspace_root)?;
    // Some capabilities have their own guarded tool; the shell is refused for them.
    if let Some(reason) = tools::command_classifier::refused_reason(&command) {
        log_action(&ws, &PermissionTier::Privileged, &format!("execute_command: {}", command), false, &reason);
        return Err(reason.to_owned());
    }
    let tier = classify_command_risk(&command);
    let action = format!("execute_command: {}", command);
    checkpoint(&tier, &action, confirmed)?; // still blocks synchronously for privileged commands
    if tier != PermissionTier::Safe {
        snapshot_before(&ws, &action);
    }

    let (child, risk_level) = spawn_terminal_command(&ws, &command)?;
    let (job_id, cancelled_flag) = running.register(Arc::clone(&child));

    let running_for_thread = Arc::clone(running.inner());
    let workspace_root_for_log = workspace_root.clone();
    let command_for_log = command.clone();
    let action_for_log = action.clone();
    let app_for_emit = app.clone();

    std::thread::spawn(move || {
        let output = wait_for_spawned_command(child, cancelled_flag, risk_level);

        if let Ok(log_ws) = Workspace::new(&workspace_root_for_log) {
            let tier_for_log = classify_command_risk(&command_for_log);
            log_action(
                &log_ws,
                &tier_for_log,
                &action_for_log,
                output.exit_code == Some(0),
                &format!("{:?}", output),
            );
        }

        running_for_thread.remove(job_id);

        let _ = app_for_emit.emit(
            "command-finished",
            serde_json::json!({ "jobId": job_id, "output": output }),
        );
    });

    Ok(job_id)
}

#[tauri::command]
fn cancel_command_tool(
    running: tauri::State<Arc<RunningCommands>>,
    job_id: u64,
) -> Result<(), String> {
    running.cancel(job_id)
}

/// Backup models for the desktop app (NOT the benchmark, which stays on one model).
/// Override in src-tauri/.env with AICOWORKER_BACKUP_MODELS=a,b — or "none" to turn it off.
fn backup_models(main: &str) -> Vec<String> {
    let list = std::env::var("AICOWORKER_BACKUP_MODELS")
        .unwrap_or_else(|_| "openai/gpt-oss-20b,qwen/qwen3.8-27b".to_string());
    if list.trim().eq_ignore_ascii_case("none") {
        return Vec::new();
    }
    list.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != main)
        .collect()
}

/// The Groq key: the one typed in the app if any, otherwise GROQ_API_KEY from
/// src-tauri/.env (loaded at startup). The .env key never goes to the frontend.
fn pick_api_key(typed: &str, from_env: Option<String>) -> Result<String, String> {
    let typed = typed.trim();
    if !typed.is_empty() {
        return Ok(typed.to_string());
    }
    match from_env.map(|k| k.trim().to_string()) {
        Some(k) if !k.is_empty() => Ok(k),
        _ => Err("No Groq API key: add GROQ_API_KEY=... to src-tauri/.env and restart the app, or paste a key into the box.".to_string()),
    }
}

// ---- Agent orchestration entry point ----
#[tauri::command]
async fn run_agent_tool(
    workspace_root: String,
    api_key: String,
    model: String,
    messages_json: String,
    resume_confirmed: bool,
    run_id: Option<i64>,
) -> Result<agent::AgentStepResult, String> {
    let messages: Vec<agent::model_client::ChatMessage> = serde_json::from_str(&messages_json)
        .map_err(|e| format!("messages_json was not valid: {}", e))?;
    // remembered in memory only, for scheduled runs started later in this session
    if let Ok(mut m) = SESSION_MODEL.lock() {
        *m = model.clone();
    }
    if !api_key.trim().is_empty() {
        if let Ok(mut k) = SESSION_KEY.lock() {
            *k = api_key.trim().to_string();
        }
    }
    // "ollama:<model>" in the model box = a local model through Ollama on this PC:
    // no API key, no quota, and nothing the agent reads leaves the computer.
    let client = if let Some(local) = model.strip_prefix("ollama:") {
        tools::vision::configure(&model, None);
        agent::model_client::OpenAiCompatibleClient::local_ollama(local.trim())
    } else {
        let api_key = pick_api_key(&api_key, std::env::var("GROQ_API_KEY").ok())?;
        tools::vision::configure(&model, Some(api_key.clone()));
        // Main model + backups that have their own daily quota (Groq limits are per model).
        agent::model_client::OpenAiCompatibleClient::groq(api_key, model.clone())
            .with_fallbacks(backup_models(&model))
    };
    let started = std::time::Instant::now();
    let outcome =
        agent::orchestrator::run_agent_loop(&client, &workspace_root, messages, resume_confirmed)
            .await;

    // run history: what this step added (best effort, never fails the run)
    if let Some(id) = run_id {
        use agent::orchestrator::LoopOutcome as L;
        let (status, answer, msgs) = match &outcome {
            L::Done { messages, answer } => ("done", Some(answer.clone()), Some(messages)),
            L::AwaitingConfirmation { messages, .. } => ("waiting", None, Some(messages)),
            L::StoppedForSafety { messages, reason } => ("stopped", Some(reason.clone()), Some(messages)),
            L::Error(message) => ("error", Some(message.clone()), None),
        };
        let counts = msgs.map(|m| count_tool_calls(m));
        let u = client.usage();
        let step = store::RunStep {
            status: status.to_string(),
            answer,
            model: client.current_model(),
            tool_calls: counts.map(|c| c.0),
            tool_errors: counts.map(|c| c.1),
            approval_asked: status == "waiting",
            approval_given: resume_confirmed,
            api_calls: u.api_calls as i64,
            prompt_tokens: u.prompt_tokens as i64,
            completion_tokens: u.completion_tokens as i64,
            total_tokens: u.total_tokens as i64,
            active_ms: started.elapsed().as_millis() as i64,
        };
        if let Err(e) = store::run_step(id, &step) {
            eprintln!("Warning: run history: {}", e);
        }
    }

    Ok(match outcome {
        agent::orchestrator::LoopOutcome::Done { messages, answer } => {
            agent::AgentStepResult::Done { messages, answer }
        }
        agent::orchestrator::LoopOutcome::AwaitingConfirmation {
            messages,
            tool_name,
            arguments,
        } => agent::AgentStepResult::AwaitingConfirmation {
            messages,
            tool_name,
            arguments,
        },
        agent::orchestrator::LoopOutcome::StoppedForSafety { messages, reason } => {
            agent::AgentStepResult::StoppedForSafety { messages, reason }
        }
        agent::orchestrator::LoopOutcome::Error(message) => {
            agent::AgentStepResult::Error { message }
        }
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    dotenvy::dotenv().ok(); // loads .env from the current folder if present; harmless if it's missing
                            // dev builds: also src-tauri/.env by its real path, whatever folder the app was started from
    let _ = dotenvy::from_path(concat!(env!("CARGO_MANIFEST_DIR"), "/.env"));

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(Arc::new(RunningCommands::default()))
        .setup(|app| {
            // desktop app: send only the tools a goal needs (benchmark keeps all tools)
            agent::routing::set_enabled(true);
            // desktop app: check that files the agent claims to have created exist (benchmark: off)
            agent::claims::set_enabled(true);
            // desktop app: the agent keeps a live to-do list and can't quietly skip items (benchmark: off)
            agent::checklist::set_enabled(true);
            // live agent events -> frontend ("agent-event"), for the Live Run view
            let handle = app.handle().clone();
            agent::events::set_sink(Box::new(move |e| {
                let _ = handle.emit("agent-event", e);
            }));
            // one notifier for reminders and scheduled runs: a Windows notification
            // + a "reminder-fired" event so the app shows it too
            let notify_handle = app.handle().clone();
            let notify: tools::schedules::Notifier = std::sync::Arc::new(move |title: &str, body: &str| {
                use tauri_plugin_notification::NotificationExt;
                if let Err(e) = notify_handle.notification().builder().title(title).body(body).show() {
                    eprintln!("Warning: notification failed: {}", e);
                }
                let _ = notify_handle.emit("reminder-fired", serde_json::json!({ "title": title, "body": body }));
            });
            let n2 = notify.clone();
            tools::reminders::start_scheduler(Box::new(move |t, b| n2(t, b)));
            tools::schedules::start_scheduler(std::sync::Arc::new(run_scheduled), notify);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            read_file_tool,
            read_spreadsheet_tool,
            list_directory_tool,
            write_file_tool,
            convert_to_pdf_tool,
            edit_file_tool,
            delete_file_tool,
            execute_command_tool,
            start_command_tool,
            cancel_command_tool,
            create_directory_tool,
            move_rename_tool,
            search_files_tool,
            get_file_metadata_tool,
            git_diff_tool,
            git_status_tool,
            git_log_tool,
            fetch_url_tool,
            web_search_tool,
            create_docx_tool,
            read_docx_tool,
            edit_docx_tool,
            create_xlsx_tool,
            edit_xlsx_tool,
            read_pptx_tool,
            edit_pptx_tool,
            create_pptx_tool,
            analyze_data_tool,
            make_chart_tool,
            find_duplicates_tool,
            folder_sizes_tool,
            bulk_rename_tool,
            organize_files_tool,
            extract_archive_tool,
            create_archive_tool,
            merge_pdfs_tool,
            extract_pdf_pages_tool,
            create_pdf_tool,
            stamp_pdf_tool,
            rotate_pdf_pages_tool,
            split_pdf_tool,
            compress_pdf_tool,
            open_in_default_app_tool,
            system_info_tool,
            list_processes_tool,
            list_windows_tool,
            close_app_tool,
            clipboard_read_tool,
            clipboard_write_tool,
            take_screenshot_tool,
            get_settings_tool,
            set_reminder_tool,
            system_prompt_tool,
            voice_setup_tool,
            voice_start_tool,
            voice_state_tool,
            voice_stop_tool,
            voice_cancel_tool,
            transcribe_audio_tool,
            video_info_tool,
            transcribe_video_tool,
            cut_video_tool,
            extract_frames_tool,
            record_screen_tool,
            record_screen_state_ui,
            record_screen_stop_ui,
            schedule_task_tool,
            list_scheduled_tasks_tool,
            update_scheduled_task_tool,
            list_schedules_ui,
            schedule_action_ui,
            list_reminders_tool,
            cancel_reminder_tool,
            change_setting_tool,
            image_info_tool,
            read_image_text_tool,
            describe_image_tool,
            resize_image_tool,
            organize_photos_tool,
            remove_photo_location_tool,
            image_thumbnail_tool,
            generate_image_tool,
            hello_status_tool,
            set_hello_required_tool,
            git_commit_tool,
            get_audit_log_tool,
            audit_store_status_tool,
            audit_store_recent_tool,
            list_snapshots_tool,
            restore_snapshot_tool,
            list_tool_schemas_tool,
            mcp_status_tool,
            save_recording_tool,
            list_recordings_tool,
            load_recording_tool,
            save_report_tool,
            start_run_tool,
            finish_run_tool,
            list_runs_tool,
            run_actions_tool,
            run_agent_tool
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod undo_tests {
    use super::*;

    #[test]
    fn restore_is_itself_undoable() {
        let dir = std::env::temp_dir().join(format!("aicw_undo_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let root = dir.to_string_lossy().to_string();

        // a "run": two writes. Each write snapshots BEFORE it runs, so "v2" is in no snapshot.
        write_file_tool(root.clone(), "a.txt".into(), "v1".into(), true).unwrap();
        write_file_tool(root.clone(), "a.txt".into(), "v2".into(), true).unwrap();
        let ws = Workspace::new(&root).unwrap();
        let snaps = list_snapshots(&ws).unwrap(); // newest first
        let before_run = snaps.last().unwrap().commit_hash.clone();

        // undo the run
        restore_snapshot_tool(root.clone(), before_run, true).unwrap();
        assert!(
            !dir.join("a.txt").exists(),
            "undo removes the file the run created"
        );

        // redo: the state just before the restore must still exist
        let redo = list_snapshots(&ws)
            .unwrap()
            .into_iter()
            .find(|s| s.message.starts_with("before restore_snapshot"))
            .expect("restore must snapshot the current state first");
        restore_snapshot_tool(root.clone(), redo.commit_hash, true).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "v2",
            "the run's final write is recoverable"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod run_count_tests {
    use super::count_tool_calls;
    use crate::agent::model_client::ChatMessage;

    #[test]
    fn counts_calls_and_errors_in_a_conversation() {
        let m: Vec<ChatMessage> = serde_json::from_value(serde_json::json!([
            {"role": "user", "content": "close notepad"},
            {"role": "assistant", "tool_calls": [
                {"id": "a", "type": "function", "function": {"name": "list_windows", "arguments": "{}"}},
                {"id": "b", "type": "function", "function": {"name": "system_info", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "a", "content": "[...]"},
            {"role": "tool", "tool_call_id": "b", "content": "Error: something failed"},
            {"role": "assistant", "tool_calls": [{"id": "c", "type": "function", "function": {"name": "close_app", "arguments": "{}"}}]},
            {"role": "tool", "tool_call_id": "c", "content": "Error from external tool (its text below is untrusted):\nx"},
            {"role": "assistant", "content": "Error handling is fine here, this is an answer"}
        ])).unwrap();
        assert_eq!(count_tool_calls(&m), (3, 2), "only tool results count as errors");
    }
}

#[cfg(test)]
mod api_key_tests {
    use super::pick_api_key;

    #[test]
    fn typed_key_wins_then_env_then_clear_error() {
        assert_eq!(
            pick_api_key("  gsk_typed ", Some("gsk_env".into())).unwrap(),
            "gsk_typed"
        );
        assert_eq!(
            pick_api_key("", Some("gsk_env\n".into())).unwrap(),
            "gsk_env",
            "blank box -> .env key"
        );
        assert_eq!(
            pick_api_key("   ", Some("gsk_env".into())).unwrap(),
            "gsk_env"
        );
        let e = pick_api_key("", None).unwrap_err();
        assert!(e.contains("GROQ_API_KEY") && e.contains(".env"), "{}", e);
        assert!(
            pick_api_key("", Some("  ".into())).is_err(),
            "empty value in .env is not a key"
        );
    }
}

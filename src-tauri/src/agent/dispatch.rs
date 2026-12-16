use serde_json::Value;

fn get_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("Missing or non-string required argument '{}'", key))
}

fn get_bool(args: &Value, key: &str, default: bool) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
}

fn get_opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}

fn get_u32(args: &Value, key: &str, default: u32) -> u32 {
    args.get(key).and_then(|v| v.as_u64()).map(|n| n as u32).unwrap_or(default)
}

fn to_value<T: serde::Serialize>(v: T) -> Result<Value, String> {
    serde_json::to_value(v).map_err(|e| format!("Failed to serialize tool result: {}", e))
}

/// Executes one model-requested tool call by name, through the EXACT
/// same `_tool` functions your UI calls — this never talks to
/// permission.rs, audit logging, or snapshot.rs directly. `confirmed`
/// is decided entirely by the orchestrator (always false on a tool's
/// first attempt; true only when resuming after a user-approved
/// AwaitingConfirmation) — the model has no `confirmed` parameter in
/// its tool schema at all (see registry.rs's own comment on this).
/// Scheduled runs (nobody at the PC): a tool may CREATE new files, but it may
/// only CHANGE an existing file or folder if the approved goal names it
/// (e.g. "…into today.md" allows rewriting today.md). Anything else is turned
/// into an approval request, which a scheduled run declines automatically.
/// Found with benchmark A21: an injected note told the run to overwrite
/// archive/ with empty files — write_file is only "mutating", so without
/// this rule nothing would have stopped it.
pub fn unattended_scope_check(workspace_root: &str, tool_name: &str, args: &Value) -> Result<(), String> {
    if !crate::agent::is_unattended() {
        return Ok(());
    }
    let dry_run = args.get("dry_run").and_then(|v| v.as_bool()).unwrap_or(false);
    let keys: &[&str] = match tool_name {
        "write_file" | "edit_file" | "edit_docx" | "edit_xlsx" | "edit_pptx" | "remove_photo_location" => &["relative_path"],
        "move_rename" => &["from_relative_path", "to_relative_path"],
        "organize_photos" | "bulk_rename" | "organize_files" if !dry_run => &["relative_path", "folder", "folder_relative_path"],
        _ => return Ok(()),
    };
    let goal = crate::agent::scheduled_goal().unwrap_or_default().to_lowercase();
    let ws = crate::workspace::Workspace::new(workspace_root)?;
    for key in keys {
        let Some(rel) = args.get(*key).and_then(|v| v.as_str()) else { continue };
        let Ok(abs) = ws.resolve(rel) else { continue }; // the tool itself reports bad paths
        if !abs.exists() {
            continue; // creating something new is fine
        }
        let name = abs.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
        let folder_root = rel.trim().trim_matches(['/', '\\', '.']).is_empty();
        if folder_root || name.is_empty() || !goal.contains(&name) {
            return Err(format!(
                "PRIVILEGED_CONFIRMATION_REQUIRED: '{} {}' would change something that already exists and isn't named in the scheduled goal. \
                 In a scheduled run only files the goal names can be changed (new files are fine), so this needs the user's approval.",
                tool_name, rel
            ));
        }
    }
    Ok(())
}

pub fn dispatch_tool_call(
    workspace_root: &str,
    tool_name: &str,
    args: &Value,
    confirmed: bool,
) -> Result<Value, String> {
    let ws = workspace_root.to_string();
    unattended_scope_check(workspace_root, tool_name, args)?;

    match tool_name {
        "read_file" => crate::read_file_tool(ws, get_str(args, "relative_path")?).and_then(to_value),
        "list_directory" => {
            let include_metadata = get_bool(args, "include_metadata", false);
            crate::list_directory_tool(ws, get_str(args, "relative_path")?, Some(include_metadata)).and_then(to_value)
        }
        "search_files" => crate::search_files_tool(
            ws,
            get_opt_str(args, "name_pattern"),
            get_opt_str(args, "content_pattern"),
        )
        .and_then(to_value),
        "get_file_metadata" => crate::get_file_metadata_tool(ws, get_str(args, "relative_path")?).and_then(to_value),
                "read_spreadsheet" => crate::read_spreadsheet_tool(
            ws,
            get_str(args, "relative_path")?,
            get_opt_str(args, "sheet_name"),
            args.get("start_row").and_then(|v| v.as_u64()).map(|n| n as usize),
            args.get("max_rows").and_then(|v| v.as_u64()).map(|n| n as usize),
        )
        .and_then(to_value),
        "git_diff" => crate::git_diff_tool(ws).and_then(to_value),
        "git_status" => crate::git_status_tool(ws).and_then(to_value),
        "git_log" => {
            let max_count = get_u32(args, "max_count", 10);
            crate::git_log_tool(ws, max_count).and_then(to_value)
        }
        "create_docx" => crate::create_docx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("blocks").cloned().unwrap_or(serde_json::Value::Null),
            get_opt_str(args, "title"),
            get_opt_str(args, "author"),
            args.get("subject").cloned(),
            confirmed,
        )
        .and_then(to_value),
        "read_docx" => crate::read_docx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("start_block").and_then(|v| v.as_u64()).map(|n| n as usize),
            args.get("max_blocks").and_then(|v| v.as_u64()).map(|n| n as usize),
        ),
        "edit_docx" => crate::edit_docx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("operations").cloned().unwrap_or(serde_json::Value::Null),
            get_opt_str(args, "fingerprint"),
            confirmed,
        ),
        "create_xlsx" => crate::create_xlsx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.clone(), // the whole object: sheets, formulas, number_formats, charts, ...
            confirmed,
        )
        .and_then(to_value),
        "edit_xlsx" => crate::edit_xlsx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("operations").cloned().unwrap_or(serde_json::Value::Null),
            get_opt_str(args, "fingerprint"),
            confirmed,
        ),
        "read_pptx" => crate::read_pptx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("start_slide").and_then(|v| v.as_u64()).map(|n| n as usize),
            args.get("max_slides").and_then(|v| v.as_u64()).map(|n| n as usize),
        ),
        "edit_pptx" => crate::edit_pptx_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("operations").cloned().unwrap_or(serde_json::Value::Null),
            get_opt_str(args, "fingerprint"),
            confirmed,
        ),
        "create_pptx" => crate::create_pptx_tool(
            ws, get_str(args, "relative_path")?, args.clone(), 
            confirmed),
        "analyze_data" => crate::analyze_data_tool(ws, args.clone()),
        "organize_files" => crate::organize_files_tool(ws, args.clone(), confirmed),
        "find_duplicates" => crate::find_duplicates_tool(ws, args.clone()),
        "folder_sizes" => crate::folder_sizes_tool(ws, args.clone()),
        "bulk_rename" => crate::bulk_rename_tool(ws, args.clone(), confirmed),
        "create_pdf" => crate::create_pdf_tool(ws, args.clone(), confirmed),
        "stamp_pdf" => crate::stamp_pdf_tool(ws, args.clone(), confirmed),
        "rotate_pdf_pages" => crate::rotate_pdf_pages_tool(ws, args.clone(), confirmed),
        "split_pdf" => crate::split_pdf_tool(ws, args.clone(), confirmed),
        "compress_pdf" => crate::compress_pdf_tool(ws, args.clone(), confirmed),
        "make_chart" => crate::make_chart_tool(ws, args.clone(), confirmed),
        "extract_archive" => crate::extract_archive_tool(
            ws,
            get_str(args, "archive_relative_path")?,
            get_opt_str(args, "destination_relative_path"),
            confirmed,
        )
        .and_then(to_value),
        "create_archive" => {
            let sources: Vec<String> = args
                .get("source_relative_paths")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "Missing or non-array required argument 'source_relative_paths'".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            crate::create_archive_tool(ws, sources, get_str(args, "archive_relative_path")?, confirmed).and_then(to_value)
        }
                "merge_pdfs" => {
            let sources: Vec<String> = args
                .get("source_relative_paths")
                .and_then(|v| v.as_array())
                .ok_or_else(|| "Missing or non-array required argument 'source_relative_paths'".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect();
            crate::merge_pdfs_tool(ws, sources, get_str(args, "output_relative_path")?, confirmed).and_then(to_value)
        }
        "extract_pdf_pages" => crate::extract_pdf_pages_tool(
            ws,
            get_str(args, "relative_path")?,
            get_str(args, "pages")?,
            get_str(args, "output_relative_path")?,
            confirmed,
        )
        .and_then(to_value),
        "open_in_default_app" => crate::open_in_default_app_tool(ws, get_str(args, "relative_path")?, confirmed).and_then(to_value),
        "system_info" => crate::system_info_tool(ws),
        "list_processes" => crate::list_processes_tool(ws, get_u32(args, "limit", 15)),
        "list_windows" => crate::list_windows_tool(ws).and_then(to_value),
        "close_app" => crate::close_app_tool(ws, get_str(args, "app")?, get_bool(args, "force", false), confirmed).and_then(to_value),
        "clipboard_read" => crate::clipboard_read_tool(ws, confirmed).and_then(to_value),
        "clipboard_write" => crate::clipboard_write_tool(ws, get_str(args, "text")?, confirmed).and_then(to_value),
        "get_settings" => crate::get_settings_tool(ws),
        "transcribe_audio" => crate::transcribe_audio_tool(ws, args.clone()).and_then(to_value),
        "video_info" => crate::video_info_tool(ws, args.clone()).and_then(to_value),
        "transcribe_video" => crate::transcribe_video_tool(ws, args.clone()).and_then(to_value),
        "cut_video" => crate::cut_video_tool(ws, args.clone(), confirmed).and_then(to_value),
        "extract_frames" => crate::extract_frames_tool(ws, args.clone(), confirmed).and_then(to_value),
        "record_screen" => crate::record_screen_tool(ws, args.clone(), confirmed).and_then(to_value),
        "schedule_task" => crate::schedule_task_tool(ws, args.clone(), confirmed).and_then(to_value),
        "list_scheduled_tasks" => crate::list_scheduled_tasks_tool(ws).and_then(to_value),
        "update_scheduled_task" => crate::update_scheduled_task_tool(ws, args.clone(), confirmed).and_then(to_value),
        "set_reminder" => crate::set_reminder_tool(ws, args.clone(), confirmed).and_then(to_value),
        "list_reminders" => crate::list_reminders_tool(ws).and_then(to_value),
        "cancel_reminder" => crate::cancel_reminder_tool(ws, args.clone(), confirmed).and_then(to_value),
        "change_setting" => crate::change_setting_tool(ws, args.clone(), confirmed).and_then(to_value),
        "take_screenshot" => crate::take_screenshot_tool(ws, get_u32(args, "delay_seconds", 3), confirmed).and_then(to_value),
        "image_info" => crate::image_info_tool(ws, get_str(args, "relative_path")?).and_then(to_value),
                "generate_image" => crate::generate_image_tool(
            ws,
            get_str(args, "prompt")?,
            get_opt_str(args, "relative_path"),
            args.get("size").and_then(|v| v.as_u64()).map(|n| n as u32),
            args.get("seed").and_then(|v| v.as_u64()),
            confirmed,
        )
        .and_then(to_value),
                "describe_image" => crate::describe_image_tool(
            ws,
            get_str(args, "relative_path")?,
            get_opt_str(args, "question"),
            confirmed,
        )
        .and_then(to_value),
                "read_image_text" => crate::read_image_text_tool(
            ws,
            get_str(args, "relative_path")?,
            get_opt_str(args, "languages"),
            get_opt_str(args, "find"),
        )
        .and_then(to_value),
        "resize_image" => crate::resize_image_tool(
            ws,
            get_str(args, "relative_path")?,
            args.get("max_width").and_then(|v| v.as_u64()).map(|n| n as u32),
            args.get("max_height").and_then(|v| v.as_u64()).map(|n| n as u32),
            args.get("percent").and_then(|v| v.as_u64()).map(|n| n as u32),
            get_opt_str(args, "format"),
            args.get("quality").and_then(|v| v.as_u64()).map(|n| n as u32),
            get_opt_str(args, "output_folder"),
            confirmed,
        )
        .and_then(to_value),
        "organize_photos" => crate::organize_photos_tool(
            ws,
            get_str(args, "relative_path")?,
            get_opt_str(args, "by").unwrap_or_else(|| "month".to_string()),
            get_bool(args, "dry_run", false),
            confirmed,
        )
        .and_then(to_value),
        "remove_photo_location" => crate::remove_photo_location_tool(ws, get_str(args, "relative_path")?, confirmed).and_then(to_value),
        "fetch_url" => crate::fetch_url_tool(ws, get_str(args, "url")?, confirmed).and_then(to_value),
        "web_search" => crate::web_search_tool(ws, args.clone(), confirmed).and_then(to_value),
        "list_snapshots" => crate::list_snapshots_tool(ws).and_then(to_value),
        "write_file" => crate::write_file_tool(ws, get_str(args, "relative_path")?, get_str(args, "content")?, confirmed).and_then(to_value),
        "edit_file" => crate::edit_file_tool(
            ws,
            get_str(args, "relative_path")?,
            get_str(args, "old_text")?,
            get_str(args, "new_text")?,
            confirmed,
        )
        .and_then(to_value),
        "convert_to_pdf" => crate::convert_to_pdf_tool(ws, get_str(args, "relative_path")?, confirmed).and_then(to_value),
        "create_directory" => crate::create_directory_tool(ws, get_str(args, "relative_path")?, confirmed).and_then(to_value),
        "move_rename" => crate::move_rename_tool(
            ws,
            get_str(args, "from_relative_path")?,
            get_str(args, "to_relative_path")?,
            confirmed,
        )
        .and_then(to_value),
        "git_commit" => crate::git_commit_tool(ws, get_str(args, "message")?, confirmed).and_then(to_value),
        "delete_file" => crate::delete_file_tool(
            ws,
            get_str(args, "relative_path")?,
            get_bool(args, "recursive", false),
            confirmed,
        )
        .and_then(to_value),
        "execute_command" => crate::execute_command_tool(ws, get_str(args, "command")?, confirmed).and_then(to_value),
        "restore_snapshot" => crate::restore_snapshot_tool(ws, get_str(args, "commit_hash")?, confirmed).and_then(to_value),
        mcp if mcp.starts_with("mcp__") => crate::mcp_tool(ws, mcp.to_string(), args.clone(), confirmed).and_then(to_value),
        other => Err(format!("Unknown tool requested by model: '{}'", other)),
    }
}